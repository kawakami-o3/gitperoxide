//! `push.recurseSubmodules` and `submodule.recurse`: each scenario pushes with the git CLI and
//! with gitperoxide from the same initial state, and compares whether the push went through, which
//! submodules stopped it, and the server's refs.

use std::path::{Path, PathBuf};

use gitperoxide::gix;
use gitperoxide::push;
use gitperoxide_testsuite::driver::{
    Driver, Expect, GitCli, PushRequest, PushResult, Remote, UpdateSpec, run_gitperoxide,
};
use gitperoxide_testsuite::git::{self, Format};
use gitperoxide_testsuite::server::Server;

const MAIN: &str = "refs/heads/main";

/// A client with a submodule `sub`, and a remote `origin` served over HTTP that has the client's
/// `main`, which the client has fetched.
///
/// The submodule's remote is the bare repository `subremote.git`, which has the submodule's
/// commit; the submodule's `origin/main` points to it.
struct Fixture {
    _dir: tempfile::TempDir,
    server: Server,
    client: PathBuf,
    srv: PathBuf,
    subremote: PathBuf,
}

fn path(p: &Path) -> &str {
    p.to_str().expect("temporary paths are UTF-8")
}

/// git with the file protocol allowed, which `git submodule add` of a local path needs.
fn run(dir: &Path, args: &[&str]) -> String {
    let mut all = vec!["-c", "protocol.file.allow=always"];
    all.extend_from_slice(args);
    git::run(dir, &all)
}

impl Fixture {
    fn new() -> Fixture {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let root = dir.path().join("root");
        let srv = root.join("srv.git");
        let subremote = dir.path().join("subremote.git");
        let subsource = dir.path().join("subsource");
        let client = dir.path().join("client");
        git::init(&srv, Format::Sha1, true);
        git::init(&subremote, Format::Sha1, true);
        git::init(&subsource, Format::Sha1, false);
        git::commit(&subsource, "a", "a\n", "sub a");
        run(&subsource, &["push", "--quiet", path(&subremote), "main"]);
        git::init(&client, Format::Sha1, false);
        git::commit(&client, "x", "x\n", "x");
        run(
            &client,
            &["submodule", "--quiet", "add", path(&subremote), "sub"],
        );
        run(&client, &["commit", "--quiet", "-m", "add sub"]);
        run(&client, &["push", "--quiet", path(&srv), "main"]);
        let server = Server::start(&root);
        run(
            &client,
            &["remote", "add", "origin", &server.url("srv.git")],
        );
        run(&client, &["fetch", "--quiet", "origin"]);
        Fixture {
            _dir: dir,
            server,
            client,
            srv,
            subremote,
        }
    }

    fn sub(&self) -> PathBuf {
        self.client.join("sub")
    }

    /// Commit in the submodule at `sub` (not pushed), record it in the client, and return the
    /// client's new commit.
    fn advance_at(&self, sub: &str, name: &str) -> String {
        git::commit(&self.client.join(sub), name, name, name);
        run(&self.client, &["add", sub]);
        run(&self.client, &["commit", "--quiet", "-m", name]);
        git::rev_parse(&self.client, "HEAD").expect("HEAD")
    }

    fn advance(&self, name: &str) -> String {
        self.advance_at("sub", name)
    }

    fn config(&self, key: &str, value: &str) {
        run(&self.client, &["config", key, value]);
    }

    fn check(&self) {
        self.config("push.recurseSubmodules", "check");
    }

    /// Push the submodule's `HEAD` to its remote.
    fn push_sub(&self) {
        run(&self.sub(), &["push", "--quiet", "origin", "HEAD:main"]);
    }

    /// Push `local` to the server's `main` directly, without a check.
    fn push_directly(&self, local: &str) {
        run(
            &self.client,
            &[
                "push",
                "--quiet",
                "--force",
                path(&self.srv),
                &format!("{local}:{MAIN}"),
            ],
        );
        run(&self.client, &["fetch", "--quiet", "origin"]);
    }

    fn named(&self, local: &str) -> PushRequest {
        self.request(Remote::Named("origin".into()), local, MAIN)
    }

    fn url(&self, local: &str) -> PushRequest {
        self.request(Remote::Url(self.server.url("srv.git")), local, MAIN)
    }

    /// Push `local`, a revision of the client, to `remote_ref`.
    fn request(&self, remote: Remote, local: &str, remote_ref: &str) -> PushRequest {
        let local = git::rev_parse(&self.client, local).expect("the revision to push");
        PushRequest::new(
            remote,
            vec![UpdateSpec::new(&local, remote_ref, Expect::FastForward)],
        )
    }
}

/// What became of a push.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    /// The updates were sent, with these results.
    Pushed(Vec<PushResult>),
    /// The check stopped it, for the submodules at these paths.
    Unpushed(Vec<String>),
    /// It failed otherwise: git stopped with an error, gitperoxide with
    /// [`push::Error::SubmoduleCheck`]. [`fails_check()`] checks git's message.
    CheckFailed,
}

fn with_git(fixture: &Fixture, request: &PushRequest) -> Outcome {
    let results = GitCli.push_all(&fixture.client, request).single();
    let errors: Vec<&String> = results
        .iter()
        .filter_map(|result| match result {
            PushResult::Error(message) => Some(message),
            _ => None,
        })
        .collect();
    let Some(message) = errors.first() else {
        return Outcome::Pushed(results);
    };
    let header = "The following submodule paths contain changes that can\nnot be found on any \
                  remote:\n";
    match message.split_once(header) {
        Some((_, rest)) => Outcome::Unpushed(
            rest.lines()
                .map_while(|line| line.strip_prefix("  "))
                .map(str::to_owned)
                .collect(),
        ),
        None => Outcome::CheckFailed,
    }
}

fn with_gitperoxide(fixture: &Fixture, request: &PushRequest) -> Outcome {
    let id = |hex: &str| gix::ObjectId::from_hex(hex.as_bytes()).expect("valid object id");
    let updates = request
        .updates
        .iter()
        .map(|update| push::Update {
            local: update.local.as_deref().map(id),
            remote_ref: update
                .remote_ref
                .as_str()
                .try_into()
                .expect("valid ref name"),
            expect: push::Expect::FastForward,
        })
        .collect();
    let result = run_gitperoxide(
        &fixture.client,
        &request.remote,
        updates,
        |prepare| prepare,
        &mut gix::progress::Discard,
    );
    match result {
        Ok(outcome) => {
            let destination = &outcome.destinations[0];
            Outcome::Pushed(
                destination
                    .updates
                    .iter()
                    .map(|update| match &update.status {
                        push::Status::Ok => PushResult::Ok,
                        push::Status::UpToDate => PushResult::UpToDate,
                        other => PushResult::Error(format!("{other:?}")),
                    })
                    .collect(),
            )
        }
        Err(failure) => match &*failure.error {
            push::Error::UnpushedSubmodules(paths) => {
                Outcome::Unpushed(paths.iter().map(ToString::to_string).collect())
            }
            push::Error::SubmoduleCheck(_) => Outcome::CheckFailed,
            other => panic!("unexpected error: {other:?}"),
        },
    }
}

/// Run `setup` on a fresh fixture for each implementation, push what it returns, and check that
/// both have `expected`, and changed the server only if the updates were sent.
///
/// The fixtures differ in their commit ids, since `.gitmodules` has the path of the submodule's
/// remote; the server's refs are compared with what they were before the push.
#[track_caller]
fn scenario(expected: Outcome, setup: impl Fn(&Fixture) -> PushRequest) {
    let run = |push: fn(&Fixture, &PushRequest) -> Outcome| {
        let fixture = Fixture::new();
        let request = setup(&fixture);
        let before = git::refs(&fixture.srv);
        let outcome = push(&fixture, &request);
        let changed = git::refs(&fixture.srv) != before;
        assert_eq!(
            changed,
            matches!(&outcome, Outcome::Pushed(results) if results.contains(&PushResult::Ok)),
            "{outcome:?}"
        );
        outcome
    };
    let git = run(with_git);
    assert_eq!(git, expected, "git");
    assert_eq!(run(with_gitperoxide), git, "gitperoxide and git disagree");
}

fn pushed() -> Outcome {
    Outcome::Pushed(vec![PushResult::Ok])
}

fn unpushed(paths: &[&str]) -> Outcome {
    Outcome::Unpushed(paths.iter().map(|path| (*path).to_owned()).collect())
}

/// Check that git fails the push that `setup` returns with a message that has `git_says`, and
/// gitperoxide with [`push::Error::SubmoduleCheck`], neither changing the server.
#[track_caller]
fn fails_check(git_says: &str, setup: impl Fn(&Fixture) -> PushRequest) {
    let fixture = Fixture::new();
    let before = git::refs(&fixture.srv);
    let request = setup(&fixture);
    let results = GitCli.push_all(&fixture.client, &request).single();
    assert_eq!(git::refs(&fixture.srv), before, "git changed the server");
    match &results[0] {
        PushResult::Error(message) => assert!(message.contains(git_says), "{message}"),
        other => panic!("git did not fail: {other:?}"),
    }
    let error = gitperoxide_error(&setup);
    assert!(error.starts_with("SubmoduleCheck("), "{error}");
}

/// Run `setup` with gitperoxide alone and return the error of the push, after checking that the
/// server did not change.
fn gitperoxide_error(setup: &dyn Fn(&Fixture) -> PushRequest) -> String {
    let fixture = Fixture::new();
    let before = git::refs(&fixture.srv);
    let request = setup(&fixture);
    let id = |hex: &str| gix::ObjectId::from_hex(hex.as_bytes()).expect("valid object id");
    let updates = request
        .updates
        .iter()
        .map(|update| push::Update {
            local: update.local.as_deref().map(id),
            remote_ref: update.remote_ref.as_str().try_into().expect("ref name"),
            expect: push::Expect::FastForward,
        })
        .collect();
    let result = run_gitperoxide(
        &fixture.client,
        &request.remote,
        updates,
        |prepare| prepare,
        &mut gix::progress::Discard,
    );
    assert_eq!(git::refs(&fixture.srv), before, "the server changed");
    format!("{:?}", result.expect_err("the push fails").error)
}

#[test]
fn unpushed_submodule_commits_stop_the_push() {
    scenario(unpushed(&["sub"]), |f| {
        f.check();
        f.named(&f.advance("b"))
    });
    scenario(pushed(), |f| {
        f.check();
        let new = f.advance("b");
        f.push_sub();
        f.named(&new)
    });
    // Without the setting, nothing is checked.
    scenario(pushed(), |f| f.named(&f.advance("b")));
    scenario(pushed(), |f| {
        f.config("push.recurseSubmodules", "false");
        f.named(&f.advance("b"))
    });
}

#[test]
fn the_last_of_both_settings_counts() {
    scenario(unpushed(&["sub"]), |f| {
        f.config("submodule.recurse", "true");
        f.check();
        f.named(&f.advance("b"))
    });
    scenario(pushed(), |f| {
        f.check();
        f.config("submodule.recurse", "false");
        f.named(&f.advance("b"))
    });
}

#[test]
fn on_demand_goes_through_where_nothing_needs_pushing() {
    scenario(pushed(), |f| {
        f.config("submodule.recurse", "true");
        let new = f.advance("b");
        f.push_sub();
        f.named(&new)
    });
    // git pushes the submodule here, which gitperoxide does not.
    let error = gitperoxide_error(&|f| {
        f.config("push.recurseSubmodules", "on-demand");
        f.named(&f.advance("b"))
    });
    assert!(error.starts_with("Unsupported("), "{error}");
}

#[test]
fn only_is_refused() {
    let error = gitperoxide_error(&|f| {
        f.config("push.recurseSubmodules", "only");
        let new = f.advance("b");
        f.push_sub();
        f.named(&new)
    });
    assert!(error.starts_with("Unsupported("), "{error}");
}

#[test]
fn values_git_fails_on_are_errors_of_the_configuration() {
    for (key, value, git_says) in [
        (
            "push.recurseSubmodules",
            "true",
            "bad push.recursesubmodules argument: true",
        ),
        (
            "push.recurseSubmodules",
            "Check",
            "bad push.recursesubmodules argument: Check",
        ),
        (
            "submodule.recurse",
            "bogus",
            "bad boolean config value 'bogus' for 'submodule.recurse'",
        ),
    ] {
        let fixture = Fixture::new();
        fixture.config(key, value);
        let new = fixture.advance("b");
        let before = git::refs(&fixture.srv);
        match &GitCli
            .push_all(&fixture.client, &fixture.named(&new))
            .single()[0]
        {
            PushResult::Error(message) => assert!(message.contains(git_says), "{message}"),
            other => panic!("git did not fail for {key}={value}: {other:?}"),
        }
        assert_eq!(git::refs(&fixture.srv), before);
        let error = gitperoxide_error(&|f| {
            f.config(key, value);
            f.named(&f.advance("b"))
        });
        assert!(error.starts_with("Configure("), "{key}={value}: {error}");
    }
}

#[test]
fn commits_without_parents_change_no_submodule() {
    scenario(pushed(), |f| {
        f.check();
        git::commit(&f.sub(), "r", "r", "r");
        run(&f.client, &["checkout", "--quiet", "--orphan", "o"]);
        run(&f.client, &["add", "-A"]);
        run(&f.client, &["commit", "--quiet", "-m", "root"]);
        f.request(Remote::Named("origin".into()), "o", "refs/heads/o")
    });
}

#[test]
fn merges_change_what_differs_from_every_parent() {
    // The merge has the gitlink of its first parent, which the remote has.
    scenario(pushed(), |f| {
        let bump = f.advance("b");
        f.push_directly(&bump);
        f.check();
        run(&f.client, &["checkout", "--quiet", "-b", "side", "HEAD~1"]);
        git::commit(&f.client, "s", "s", "s");
        run(&f.client, &["checkout", "--quiet", "main"]);
        run(&f.client, &["merge", "--quiet", "--no-edit", "side"]);
        f.named("main")
    });
    // The merge has the gitlink of its second parent.
    scenario(pushed(), |f| {
        let bump = f.advance("b");
        f.push_directly(&bump);
        f.check();
        run(&f.client, &["checkout", "--quiet", "-b", "side", "HEAD~1"]);
        git::commit(&f.client, "s", "s", "s");
        run(&f.client, &["merge", "--quiet", "--no-edit", "main"]);
        f.request(Remote::Named("origin".into()), "side", "refs/heads/side")
    });
    // The merge has a gitlink of its own.
    scenario(unpushed(&["sub"]), |f| {
        let bump = f.advance("b");
        f.push_directly(&bump);
        f.check();
        run(&f.client, &["checkout", "--quiet", "-b", "side", "HEAD~1"]);
        git::commit(&f.client, "s", "s", "s");
        run(&f.client, &["merge", "--quiet", "--no-commit", "main"]);
        git::commit(&f.sub(), "e", "e", "evil");
        run(&f.client, &["add", "sub"]);
        run(&f.client, &["commit", "--quiet", "-m", "evil merge"]);
        f.request(Remote::Named("origin".into()), "side", "refs/heads/side")
    });
}

#[test]
fn submodules_git_cannot_tell_about_go_through() {
    // No remote-tracking refs in the submodule.
    scenario(pushed(), |f| {
        f.check();
        let new = f.advance("b");
        run(&f.sub(), &["update-ref", "-d", "refs/remotes/origin/main"]);
        run(&f.sub(), &["update-ref", "-d", "refs/remotes/origin/HEAD"]);
        f.named(&new)
    });
    // Not checked out.
    scenario(pushed(), |f| {
        f.check();
        let new = f.advance("b");
        run(&f.client, &["submodule", "--quiet", "deinit", "-f", "sub"]);
        f.named(&new)
    });
    // The commit is reachable from no ref.
    scenario(pushed(), |f| {
        f.check();
        let new = f.advance("b");
        run(&f.sub(), &["checkout", "--quiet", "--detach", "HEAD~1"]);
        run(&f.sub(), &["branch", "--quiet", "-f", "main", "HEAD"]);
        f.named(&new)
    });
    // The submodule lacks the commit.
    scenario(pushed(), |f| {
        f.check();
        let fake = "1".repeat(40);
        run(
            &f.client,
            &["update-index", "--cacheinfo", &format!("160000,{fake},sub")],
        );
        run(&f.client, &["commit", "--quiet", "-m", "fake"]);
        f.named("HEAD")
    });
    // A ref of the submodule leads to a missing object.
    scenario(pushed(), |f| {
        f.check();
        let new = f.advance("b");
        let git_dir = PathBuf::from(run(&f.sub(), &["rev-parse", "--absolute-git-dir"]));
        std::fs::write(
            git_dir.join("refs/heads/broken"),
            format!("{}\n", "2".repeat(40)),
        )
        .expect("write ref");
        f.named(&new)
    });
}

#[test]
fn refs_and_heads_of_the_submodule_count() {
    // Reachable from a detached HEAD alone.
    scenario(unpushed(&["sub"]), |f| {
        f.check();
        let new = f.advance("b");
        run(&f.sub(), &["checkout", "--quiet", "--detach"]);
        run(&f.sub(), &["branch", "--quiet", "-f", "main", "HEAD~1"]);
        f.named(&new)
    });
    // Reachable from an annotated tag alone.
    scenario(unpushed(&["sub"]), |f| {
        f.check();
        let new = f.advance("b");
        run(&f.sub(), &["tag", "-a", "-m", "t", "v1"]);
        run(&f.sub(), &["checkout", "--quiet", "--detach", "HEAD~1"]);
        run(&f.sub(), &["branch", "--quiet", "-f", "main", "HEAD"]);
        f.named(&new)
    });
    // Reachable from the HEAD of another worktree of the submodule alone.
    scenario(unpushed(&["sub"]), |f| {
        f.check();
        let new = f.advance("b");
        let other = f.client.parent().expect("parent").join("subworktree");
        run(
            &f.sub(),
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                path(&other),
                "HEAD",
            ],
        );
        run(&f.sub(), &["checkout", "--quiet", "--detach", "HEAD~1"]);
        run(&f.sub(), &["branch", "--quiet", "-f", "main", "HEAD"]);
        f.named(&new)
    });
    // On a remote of the submodule other than `origin`.
    scenario(pushed(), |f| {
        f.check();
        let new = f.advance("b");
        run(&f.sub(), &["update-ref", "refs/remotes/other/x", "HEAD"]);
        f.named(&new)
    });
    // A symbolic remote-tracking ref to a ref that does not exist is passed over.
    scenario(unpushed(&["sub"]), |f| {
        f.check();
        let new = f.advance("b");
        run(
            &f.sub(),
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/gone",
            ],
        );
        f.named(&new)
    });
}

#[test]
fn submodules_are_found_by_name_at_their_current_path() {
    // Moved after the commit that changed it.
    scenario(unpushed(&["sub2"]), |f| {
        f.check();
        let new = f.advance("b");
        run(&f.client, &["mv", "sub", "sub2"]);
        run(&f.client, &["commit", "--quiet", "-m", "move"]);
        f.named(&new)
    });
    // The worktree's file names it without a path.
    scenario(pushed(), |f| {
        f.check();
        let new = f.advance("b");
        std::fs::write(
            f.client.join(".gitmodules"),
            "[submodule \"sub\"]\n\turl = x\n",
        )
        .expect("write .gitmodules");
        f.named(&new)
    });
    // Without `.gitmodules`, the path is the name.
    scenario(unpushed(&["sub"]), |f| {
        f.check();
        f.advance("b");
        run(&f.client, &["rm", "--quiet", "--cached", ".gitmodules"]);
        std::fs::remove_file(f.client.join(".gitmodules")).expect("remove .gitmodules");
        run(&f.client, &["commit", "--quiet", "-m", "no .gitmodules"]);
        f.named("HEAD")
    });
    // A broken `.gitmodules` of the commit is read up to the error.
    scenario(unpushed(&["sub"]), |f| {
        f.check();
        git::commit(&f.sub(), "w", "w", "w");
        let blob = git::run_with(
            &f.client,
            &["hash-object", "-w", "--stdin"],
            b"[submodule \"sub\"\n\tpath = sub\n",
            &[],
        );
        let sub = git::rev_parse(&f.sub(), "HEAD").expect("HEAD");
        run(
            &f.client,
            &[
                "update-index",
                "--cacheinfo",
                &format!("100644,{blob},.gitmodules"),
            ],
        );
        run(
            &f.client,
            &["update-index", "--cacheinfo", &format!("160000,{sub},sub")],
        );
        run(&f.client, &["commit", "--quiet", "-m", "broken"]);
        run(
            &f.client,
            &["checkout", "--quiet", "HEAD~1", "--", ".gitmodules"],
        );
        f.named("HEAD")
    });
    // A broken `.gitmodules` in the worktree.
    fails_check("bad config line", |f| {
        f.check();
        let new = f.advance("b");
        std::fs::write(f.client.join(".gitmodules"), "[submodule \"sub\"\n")
            .expect("write .gitmodules");
        f.named(&new)
    });
}

#[test]
fn several_submodules_are_listed_in_order() {
    scenario(unpushed(&["a-sub", "sub"]), |f| {
        f.check();
        run(
            &f.client,
            &["submodule", "--quiet", "add", path(&f.subremote), "a-sub"],
        );
        run(&f.client, &["commit", "--quiet", "-m", "add a-sub"]);
        f.advance("b");
        f.named(&f.advance_at("a-sub", "c"))
    });
}

#[test]
fn pushes_to_urls_check_the_whole_history() {
    // The remote has the commit that changed the submodule; by name, it is not checked.
    scenario(pushed(), |f| {
        let bump = f.advance("b");
        f.push_directly(&bump);
        f.check();
        f.named(&git::commit(&f.client, "y", "y", "y"))
    });
    // By URL, there are no remote-tracking refs to leave it out.
    scenario(unpushed(&["sub"]), |f| {
        let bump = f.advance("b");
        f.push_directly(&bump);
        f.check();
        f.url(&git::commit(&f.client, "y", "y", "y"))
    });
}

#[test]
fn deletions_are_not_checked_and_tags_are_peeled() {
    scenario(Outcome::Pushed(vec![PushResult::Ok]), |f| {
        f.check();
        f.advance("b");
        f.push_directly("HEAD~1");
        run(
            &f.client,
            &["push", "--quiet", path(&f.srv), "HEAD~1:refs/heads/old"],
        );
        PushRequest::new(
            Remote::Named("origin".into()),
            vec![UpdateSpec::delete("refs/heads/old", Expect::FastForward)],
        )
    });
    scenario(unpushed(&["sub"]), |f| {
        f.check();
        f.advance("b");
        run(&f.client, &["tag", "-a", "-m", "t", "v1"]);
        f.request(Remote::Named("origin".into()), "v1", "refs/tags/v1")
    });
}

#[test]
fn gitlinks_git_fails_on_are_errors() {
    // A gitlink that names a blob of the submodule.
    fails_check("is a blob, not a commit", |f| {
        f.check();
        let blob = git::run_with(&f.sub(), &["hash-object", "-w", "--stdin"], b"zz\n", &[]);
        run(
            &f.client,
            &["update-index", "--cacheinfo", &format!("160000,{blob},sub")],
        );
        run(&f.client, &["commit", "--quiet", "-m", "blob"]);
        f.named("HEAD")
    });
}

#[cfg(unix)]
#[test]
fn submodule_paths_through_symbolic_links_are_errors() {
    fails_check("not to be a symbolic link", |f| {
        f.check();
        let new = f.advance("b");
        let real = f.client.parent().expect("parent").join("realsub");
        std::fs::rename(f.sub(), &real).expect("move submodule");
        std::os::unix::fs::symlink(&real, f.sub()).expect("symlink");
        f.named(&new)
    });
}

#[test]
fn bare_repositories_are_not_checked() {
    let fixture = Fixture::new();
    fixture.advance("b");
    let bare = fixture.client.parent().expect("parent").join("bare.git");
    run(
        fixture.client.parent().expect("parent"),
        &[
            "clone",
            "--quiet",
            "--bare",
            path(&fixture.client),
            path(&bare),
        ],
    );
    run(&bare, &["config", "push.recurseSubmodules", "check"]);
    let request = PushRequest::new(
        Remote::Url(fixture.server.url("srv.git")),
        vec![UpdateSpec::new("main", "refs/heads/x", Expect::FastForward)],
    );
    let id = git::rev_parse(&bare, "main").expect("main");
    let result = run_gitperoxide(
        &bare,
        &request.remote,
        vec![push::Update {
            local: Some(gix::ObjectId::from_hex(id.as_bytes()).expect("id")),
            remote_ref: "refs/heads/x".try_into().expect("ref name"),
            expect: push::Expect::FastForward,
        }],
        |prepare| prepare,
        &mut gix::progress::Discard,
    );
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        GitCli.push_all(&bare, &request).single(),
        vec![PushResult::UpToDate]
    );
    // A value git fails on is still an error.
    run(&bare, &["config", "push.recurseSubmodules", "bogus"]);
    let result = run_gitperoxide(
        &bare,
        &request.remote,
        vec![push::Update {
            local: Some(gix::ObjectId::from_hex(id.as_bytes()).expect("id")),
            remote_ref: "refs/heads/y".try_into().expect("ref name"),
            expect: push::Expect::FastForward,
        }],
        |prepare| prepare,
        &mut gix::progress::Discard,
    );
    let error = format!("{:?}", result.expect_err("a bad value fails").error);
    assert!(error.starts_with("Configure("), "{error}");
}

#[test]
fn grafts_stop_the_check() {
    // git applies the graft, which gix does not; gitperoxide fails rather than check without it.
    let error = gitperoxide_error(&|f| {
        f.check();
        let new = f.advance("b");
        let graft = git::rev_parse(&f.client, "HEAD~1").expect("parent");
        std::fs::create_dir_all(f.client.join(".git/info")).expect("create info");
        std::fs::write(f.client.join(".git/info/grafts"), format!("{graft}\n"))
            .expect("write grafts");
        f.named(&new)
    });
    assert!(error.starts_with("SubmoduleCheck("), "{error}");
    // A file without a graft line is no graft.
    scenario(unpushed(&["sub"]), |f| {
        f.check();
        let new = f.advance("b");
        std::fs::create_dir_all(f.client.join(".git/info")).expect("create info");
        std::fs::write(f.client.join(".git/info/grafts"), "# none\n\n  \n").expect("write grafts");
        f.named(&new)
    });
}

/// Point `name` in `repo` to a new annotated tag of an object that does not exist.
fn broken_tag(repo: &Path, name: &str) {
    let missing = "3".repeat(40);
    let tag = format!("object {missing}\ntype commit\ntag broken\ntagger t <t@e> 0 +0000\n\nb\n");
    let id = git::run_with(
        repo,
        &["hash-object", "-t", "tag", "-w", "--stdin", "--literally"],
        tag.as_bytes(),
        &[],
    );
    git::run(repo, &["update-ref", name, &id]);
}

#[test]
fn tags_of_missing_objects_are_left_out() {
    // A remote-tracking ref of the superproject.
    scenario(pushed(), |f| {
        f.check();
        let new = f.advance("b");
        f.push_sub();
        broken_tag(&f.client, "refs/remotes/origin/broken");
        f.named(&new)
    });
    // A ref of the submodule, which still has commits to push.
    scenario(unpushed(&["sub"]), |f| {
        f.check();
        let new = f.advance("b");
        broken_tag(&f.sub(), "refs/tags/broken");
        f.named(&new)
    });
    // A remote-tracking ref of the superproject to a missing object.
    fails_check("bad object origin/broken", |f| {
        f.check();
        let new = f.advance("b");
        f.push_sub();
        std::fs::write(
            f.client.join(".git/refs/remotes/origin/broken"),
            format!("{}\n", "4".repeat(40)),
        )
        .expect("write ref");
        f.named(&new)
    });
}

#[test]
fn the_worktree_gitmodules_comes_from_the_file_the_index_or_head() {
    // Moved to `sub2`, which the index has, and not the file.
    scenario(unpushed(&["sub2"]), |f| {
        f.check();
        let new = f.advance("b");
        run(&f.client, &["mv", "sub", "sub2"]);
        std::fs::remove_file(f.client.join(".gitmodules")).expect("remove .gitmodules");
        f.named(&new)
    });
    // Moved to `sub2`, which `HEAD` has, and neither the file nor the index.
    scenario(unpushed(&["sub2"]), |f| {
        f.check();
        let new = f.advance("b");
        run(&f.client, &["mv", "sub", "sub2"]);
        run(&f.client, &["commit", "--quiet", "-m", "move"]);
        run(&f.client, &["rm", "--quiet", "--cached", ".gitmodules"]);
        std::fs::remove_file(f.client.join(".gitmodules")).expect("remove .gitmodules");
        f.named(&new)
    });
    // A file that cannot be read is no `.gitmodules`, and the index is not read.
    #[cfg(unix)]
    scenario(pushed(), |f| {
        f.check();
        let new = f.advance("b");
        run(&f.client, &["mv", "sub", "sub2"]);
        run(&f.client, &["commit", "--quiet", "-m", "move"]);
        std::fs::remove_file(f.client.join(".gitmodules")).expect("remove .gitmodules");
        std::os::unix::fs::symlink("nowhere", f.client.join(".gitmodules")).expect("symlink");
        f.named(&new)
    });
    scenario(pushed(), |f| {
        f.check();
        let new = f.advance("b");
        run(&f.client, &["mv", "sub", "sub2"]);
        run(&f.client, &["commit", "--quiet", "-m", "move"]);
        std::fs::remove_file(f.client.join(".gitmodules")).expect("remove .gitmodules");
        std::fs::create_dir(f.client.join(".gitmodules")).expect("create directory");
        f.named(&new)
    });
    // While the file has a conflict, none is read.
    scenario(pushed(), |f| {
        f.check();
        let new = f.advance("b");
        run(&f.client, &["mv", "sub", "sub2"]);
        run(&f.client, &["commit", "--quiet", "-m", "move"]);
        let blob = git::rev_parse(&f.client, "HEAD:.gitmodules").expect(".gitmodules");
        let conflict: String = (1..=3)
            .map(|stage| format!("100644 {blob} {stage}\t.gitmodules\n"))
            .collect();
        run(&f.client, &["rm", "--quiet", "--cached", ".gitmodules"]);
        git::run_with(
            &f.client,
            &["update-index", "--index-info"],
            conflict.as_bytes(),
            &[],
        );
        f.named(&new)
    });
}

#[test]
fn urls_count_as_given_for_remote_tracking_refs() {
    // The URL is an alias that `insteadOf` rewrites; its remote-tracking refs leave out the
    // commit that changed the submodule.
    scenario(pushed(), |f| {
        let bump = f.advance("b");
        f.push_directly(&bump);
        f.check();
        f.config(&format!("url.{}.insteadOf", f.server.url("")), "alias/");
        run(
            &f.client,
            &["update-ref", "refs/remotes/alias/srv.git/main", &bump],
        );
        let new = git::commit(&f.client, "y", "y", "y");
        f.request(Remote::Url("alias/srv.git".into()), &new, MAIN)
    });
}

#[test]
fn replaced_commits_are_walked_as_replaced() {
    // The commit that changed the submodule is replaced by one that does not.
    scenario(pushed(), |f| {
        f.check();
        let new = f.advance("b");
        let parent = git::rev_parse(&f.client, "HEAD~1").expect("parent");
        let tree = git::rev_parse(&f.client, "HEAD~1^{tree}").expect("tree");
        let replacement = git::run(&f.client, &["commit-tree", &tree, "-p", &parent, "-m", "r"]);
        run(&f.client, &["replace", &new, &replacement]);
        f.named(&new)
    });
}

#[test]
fn objects_a_promisor_remote_would_bring_stop_the_check() {
    // git fetches the object; gix does not.
    let error = gitperoxide_error(&|f| {
        f.check();
        run(&f.sub(), &["config", "remote.origin.promisor", "true"]);
        let fake = "1".repeat(40);
        run(
            &f.client,
            &["update-index", "--cacheinfo", &format!("160000,{fake},sub")],
        );
        run(&f.client, &["commit", "--quiet", "-m", "fake"]);
        f.named("HEAD")
    });
    assert!(error.starts_with("SubmoduleCheck("), "{error}");
}

#[test]
fn trees_are_refused() {
    // gitperoxide refuses to push an object that does not lead to a commit; the check passes it
    // over.
    let error = gitperoxide_error(&|f| {
        f.check();
        f.advance("b");
        f.request(
            Remote::Named("origin".into()),
            "HEAD^{tree}",
            "refs/heads/tree",
        )
    });
    assert!(error.starts_with("Unsupported("), "{error}");
}

#[test]
fn heads_of_the_main_worktree_of_a_submodule_count() {
    // The submodule is a linked worktree of another repository, whose main worktree alone has
    // the commit.
    scenario(unpushed(&["sub"]), |f| {
        f.check();
        let new = f.advance("b");
        let commit = git::rev_parse(&f.sub(), "HEAD").expect("submodule HEAD");
        let home = f.client.parent().expect("parent").join("subhome");
        run(
            f.client.parent().expect("parent"),
            &["clone", "--quiet", path(&f.subremote), path(&home)],
        );
        run(&home, &["fetch", "--quiet", path(&f.sub()), &commit]);
        run(&home, &["checkout", "--quiet", "--detach", &commit]);
        std::fs::remove_dir_all(f.sub()).expect("remove submodule");
        run(
            &home,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                path(&f.sub()),
                "HEAD~1",
            ],
        );
        f.named(&new)
    });
}

#[test]
fn missing_gitmodules_of_a_commit_are_none() {
    // git reads no submodules from a `.gitmodules` blob it lacks, and takes the path for the name.
    scenario(unpushed(&["sub"]), |f| {
        f.check();
        let new = f.advance("b");
        let fake = "5".repeat(40);
        let entries: String = git::run(&f.client, &["ls-tree", &new])
            .lines()
            .map(|line| match line.split_once('\t') {
                Some((_, ".gitmodules")) => format!("100644 blob {fake}\t.gitmodules\n"),
                _ => format!("{line}\n"),
            })
            .collect();
        let tree = git::run_with(&f.client, &["mktree", "--missing"], entries.as_bytes(), &[]);
        let commit = git::run(
            &f.client,
            &["commit-tree", &tree, "-p", "HEAD~1", "-m", "c"],
        );
        f.named(&commit)
    });
}

#[test]
fn absolute_paths_stop_the_check() {
    // git looks for the repository below the worktree and runs `git rev-list` at the path as it
    // is, which can be two repositories.
    let error = gitperoxide_error(&|f| {
        f.check();
        let new = f.advance("b");
        let absolute = f.sub().to_str().expect("UTF-8").replace('\\', "/");
        run(
            &f.client,
            &[
                "config",
                "--file",
                ".gitmodules",
                "submodule.sub.path",
                &absolute,
            ],
        );
        f.named(&new)
    });
    assert!(error.starts_with("SubmoduleCheck("), "{error}");
}

#[test]
fn gitmodules_a_promisor_remote_would_bring_stop_the_check() {
    // git fetches the `.gitmodules` blob that the superproject lacks; gix does not.
    let error = gitperoxide_error(&|f| {
        f.check();
        let new = f.advance("b");
        f.config("remote.origin.promisor", "true");
        let fake = "5".repeat(40);
        let entries: String = git::run(&f.client, &["ls-tree", &new])
            .lines()
            .map(|line| match line.split_once('\t') {
                Some((_, ".gitmodules")) => format!("100644 blob {fake}\t.gitmodules\n"),
                _ => format!("{line}\n"),
            })
            .collect();
        let tree = git::run_with(&f.client, &["mktree", "--missing"], entries.as_bytes(), &[]);
        let commit = git::run(
            &f.client,
            &["commit-tree", &tree, "-p", "HEAD~1", "-m", "c"],
        );
        f.named(&commit)
    });
    assert!(error.starts_with("SubmoduleCheck("), "{error}");
}

#[test]
fn absolute_names_stop_the_check() {
    // The commit's `.gitmodules` names the submodule by an absolute path, which git takes for
    // its path where the worktree's file does not name it.
    let error = gitperoxide_error(&|f| {
        f.check();
        git::commit(&f.sub(), "b", "b", "b");
        let absolute = f.sub().to_str().expect("UTF-8").replace('\\', "/");
        let gitmodules = format!("[submodule \"{absolute}\"]\n\tpath = sub\n");
        std::fs::write(f.client.join(".gitmodules"), &gitmodules).expect("write .gitmodules");
        run(&f.client, &["add", ".gitmodules", "sub"]);
        run(&f.client, &["commit", "--quiet", "-m", "absolute name"]);
        // The worktree's file does not name it.
        std::fs::write(f.client.join(".gitmodules"), "").expect("write .gitmodules");
        f.named("HEAD")
    });
    assert!(error.starts_with("SubmoduleCheck("), "{error}");
}

#[test]
fn worktree_heads_that_do_not_resolve_are_passed_over() {
    // A linked worktree of the submodule whose `HEAD` is gone; git leaves it out of `--all`.
    scenario(unpushed(&["sub"]), |f| {
        f.check();
        let new = f.advance("b");
        let other = f.client.parent().expect("parent").join("subworktree");
        run(
            &f.sub(),
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                path(&other),
                "HEAD~1",
            ],
        );
        let git_dir = PathBuf::from(run(&other, &["rev-parse", "--absolute-git-dir"]));
        std::fs::remove_file(git_dir.join("HEAD")).expect("remove HEAD");
        f.named(&new)
    });
    // A `HEAD` that cannot be read.
    scenario(unpushed(&["sub"]), |f| {
        f.check();
        let new = f.advance("b");
        let other = f.client.parent().expect("parent").join("subworktree");
        run(
            &f.sub(),
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                path(&other),
                "HEAD~1",
            ],
        );
        let git_dir = PathBuf::from(run(&other, &["rev-parse", "--absolute-git-dir"]));
        std::fs::write(git_dir.join("HEAD"), "garbage\n").expect("write HEAD");
        f.named(&new)
    });
    // A linked worktree with an empty `gitdir` file, whose `HEAD` alone has the commit, is no
    // worktree for git, which then cannot tell and lets the push through.
    scenario(pushed(), |f| {
        f.check();
        let new = f.advance("b");
        let commit = git::rev_parse(&f.sub(), "HEAD").expect("submodule HEAD");
        let other = f.client.parent().expect("parent").join("subworktree");
        run(
            &f.sub(),
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                path(&other),
                &commit,
            ],
        );
        run(&f.sub(), &["checkout", "--quiet", "--detach", "HEAD~1"]);
        run(&f.sub(), &["branch", "--quiet", "-f", "main", "HEAD"]);
        let git_dir = PathBuf::from(run(&other, &["rev-parse", "--absolute-git-dir"]));
        std::fs::write(git_dir.join("gitdir"), "").expect("empty gitdir");
        f.named(&new)
    });
}

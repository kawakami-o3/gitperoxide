//! Scenarios of pulls that are compared with `git pull --ff-only` (Safe) and with `git fetch`
//! followed by `git reset --hard` (Force), for all object formats.

use std::sync::atomic::AtomicBool;

use gitperoxide::gix;
use gitperoxide::pull;
use gitperoxide_testsuite::driver::{Mode, open};
use gitperoxide_testsuite::fetch::Repo;
use gitperoxide_testsuite::git::{self, Format};
use gitperoxide_testsuite::pull::{State, git_pull, pull};
use gitperoxide_testsuite::server::Server;

/// The usual fetch refspec.
const ALL: &str = "fetch = +refs/heads/*:refs/remotes/origin/*\n";

type Step = fn(&Repo);

/// A server repository with `main` (two commits) and `topic` (one more on the first of them), and
/// clients that fetched from it and then pull.
struct Scenario {
    name: &'static str,
    /// What follows the `url` in `[remote "origin"]`.
    remote: &'static str,
    /// Changes on the server before the clients fetch.
    server: Step,
    /// How the clients are set up after they fetched.
    client: Step,
    /// Changes on the server after that.
    later: Step,
    /// The modes to compare.
    modes: &'static [Mode],
    /// Whether the pull succeeds with Safe and with Force.
    succeeds: [bool; 2],
}

impl Default for Scenario {
    fn default() -> Self {
        Scenario {
            name: "",
            remote: ALL,
            server: |_| {},
            client: track,
            later: advance,
            modes: &[Mode::Safe, Mode::Force],
            succeeds: [true, true],
        }
    }
}

/// Check out `main` with `origin/main` as its upstream.
fn track(client: &Repo) {
    client.git(&["checkout", "-q", "-B", "main", "--track", "origin/main"]);
}

/// Leave `HEAD` unborn at `main`, whose upstream is `main` of `origin`.
fn unborn(client: &Repo) {
    client.configure("[branch \"main\"]\n\tremote = origin\n\tmerge = refs/heads/main\n");
}

/// Track `origin/main`, with a commit on `main` that it does not have.
fn local_commit(client: &Repo) {
    track(client);
    client.commit("refs/heads/main", "l1");
    client.git(&["reset", "-q", "--hard"]);
}

/// Add a commit to `main` that adds a file, changes `dir/file` and removes another.
fn advance(server: &Repo) {
    server.commit("refs/heads/main", "c3");
}

fn write(client: &Repo, path: &str, content: &str) {
    let path = client.path.join(path);
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("create directories");
    std::fs::write(path, content).expect("write the file");
}

fn check(scenario: &Scenario) {
    for format in Format::ALL {
        for &mode in scenario.modes {
            let what = format!("{} ({}, {mode:?})", scenario.name, format.as_str());
            let [git, own] = run(scenario, format, mode, &what);
            assert_eq!(git, own, "{what}");
            assert_eq!(own.0, scenario.succeeds[mode as usize], "{what}");
        }
    }
}

fn run(scenario: &Scenario, format: Format, mode: Mode, what: &str) -> [(bool, State); 2] {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let server_repo = Repo::init(&dir.path().join("root/srv.git"), format, true);
    server_repo.commit("refs/heads/main", "c1");
    server_repo.git(&["branch", "topic", "main"]);
    server_repo.commit("refs/heads/main", "c2");
    server_repo.commit("refs/heads/topic", "t1");
    (scenario.server)(&server_repo);
    let server = Server::start(&dir.path().join("root"));
    let clients = ["git", "own"].map(|name| {
        let client = Repo::init(&dir.path().join(name).join("client"), format, false);
        client.configure(&format!(
            "[remote \"origin\"]\n\turl = {}\n{}",
            server.url("srv.git"),
            scenario.remote
        ));
        client.git(&["fetch", "--quiet", "origin"]);
        (scenario.client)(&client);
        client
    });
    (scenario.later)(&server_repo);
    let [git, own] = clients;

    let (success, stderr) = git_pull(&git.path, mode);
    let git_run = (success, State::take(&git.path));
    let result = pull(&own.path, mode, |prepare| prepare);
    let own_run = (result.is_ok(), State::take(&own.path));
    if git_run != own_run {
        eprintln!("{what}\n{stderr}\n{result:#?}");
    }
    assert!(own.leftovers().is_empty(), "{what}: {:?}", own.leftovers());
    if own_run.0 {
        let fsck = git::output(&own.path, &["fsck", "--connectivity-only"]);
        assert!(fsck.status.success(), "{what}: {fsck:?}");
    }
    [git_run, own_run]
}

macro_rules! scenarios {
    ($($name:ident: { $($field:ident: $value:expr),* $(,)? })*) => {$(
        #[test]
        fn $name() {
            check(&Scenario {
                name: stringify!($name),
                $($field: $value,)*
                ..Default::default()
            });
        }
    )*};
}

scenarios! {
    // How `HEAD` relates to what is merged.
    fast_forward: {}
    up_to_date: { later: |_| {} }
    ahead: {
        client: local_commit,
        later: |_| {},
    }
    diverged: { succeeds: [false, false],
        client: local_commit,
    }
    // The commits are there, but `HEAD` is past the boundary.
    past_the_shallow_boundary: { succeeds: [false, false],
        client: |c| {
            track(c);
            c.git(&["reset", "-q", "--hard", "main~1"]);
            c.git(&["fetch", "--quiet", "--depth=1", "origin"]);
        },
        later: |_| {},
    }
    at_the_shallow_boundary: {
        client: |c| { track(c); c.git(&["fetch", "--quiet", "--depth=1", "origin"]); },
    }
    unborn_branch: { client: unborn }
    unborn_branch_with_staged_files: {
        client: |c| { unborn(c); write(c, "staged", "s\n"); c.git(&["add", "staged"]); },
    }
    unborn_branch_with_orig_head: {
        client: |c| {
            unborn(c);
            let id = c.id("origin/topic");
            std::fs::write(c.git_dir.join("ORIG_HEAD"), format!("{id}\n")).expect("write it");
        },
    }
    detached_with_patterns: { succeeds: [false, false],
        client: |c| { track(c); c.git(&["checkout", "-q", "--detach"]); },
    }
    detached_with_one_branch: {
        remote: "fetch = +refs/heads/main:refs/remotes/origin/main\n",
        client: |c| { c.git(&["checkout", "-q", "--detach", "origin/main"]); },
    }
    detached_with_one_branch_up_to_date: {
        remote: "fetch = +refs/heads/main:refs/remotes/origin/main\n",
        client: |c| { c.git(&["checkout", "-q", "--detach", "origin/main"]); },
        later: |_| {},
    }
    annotated_tag: {
        remote: "fetch = +refs/heads/*:refs/remotes/origin/*\nfetch = +refs/tags/*:refs/tags/*\n",
        client: |c| { track(c); c.git(&["config", "branch.main.merge", "refs/tags/v1"]); },
        later: |s| { advance(s); s.git(&["tag", "-a", "-m", "v1", "v1", "main"]); },
    }

    // What is merged.
    no_upstream: { succeeds: [false, false],
        client: |c| { c.git(&["checkout", "-q", "-B", "main", "--no-track", "origin/main"]); },
    }
    no_remote: { succeeds: [false, false],
        client: |c| { track(c); c.git(&["remote", "remove", "origin"]); },
    }
    remotes_without_origin: { succeeds: [false, false],
        client: |c| {
            track(c);
            c.git(&["remote", "rename", "origin", "up"]);
            c.git(&["remote", "add", "other", "unused"]);
            c.git(&["config", "--unset", "branch.main.remote"]);
        },
    }
    // `branch.main.merge` counts only with `branch.main.remote`.
    only_remote_not_origin: { succeeds: [false, false],
        client: |c| {
            track(c);
            c.git(&["remote", "rename", "origin", "up"]);
            c.git(&["config", "--unset", "branch.main.remote"]);
        },
    }
    only_remote_not_origin_with_one_branch: {
        remote: "fetch = +refs/heads/main:refs/remotes/origin/main\n",
        client: |c| {
            track(c);
            c.git(&["remote", "rename", "origin", "up"]);
            c.git(&["config", "--unset", "branch.main.remote"]);
            c.git(&["config", "--unset", "branch.main.merge"]);
        },
    }
    upstream_not_on_the_remote: { succeeds: [false, false],
        client: |c| { track(c); c.git(&["config", "branch.main.merge", "refs/heads/gone"]); },
    }
    two_upstreams: { succeeds: [false, false],
        client: |c| {
            track(c);
            c.git(&["config", "--add", "branch.main.merge", "refs/heads/topic"]);
        },
    }
    upstream_outside_the_refspecs: {
        remote: "fetch = +refs/heads/topic:refs/remotes/origin/topic\n",
        client: |c| {
            c.git(&["checkout", "-q", "-B", "main", "--no-track", c.id("origin/topic").as_str()]);
            c.git(&["config", "branch.main.remote", "origin"]);
            c.git(&["config", "branch.main.merge", "refs/heads/main"]);
            c.git(&["reset", "-q", "--hard", "origin/topic~1"]);
        },
    }
    upstream_by_short_name: {
        client: |c| { track(c); c.git(&["config", "branch.main.merge", "main"]); },
    }
    remote_without_refspecs: {
        remote: "",
        client: |c| {
            c.git(&["fetch", "-q", "origin", "main:refs/remotes/origin/main"]);
            c.git(&["checkout", "-q", "-B", "main", "--no-track", "origin/main"]);
        },
    }

    remotes_with_a_section_without_keys: {
        remote: "fetch = +refs/heads/main:refs/remotes/origin/main\n[remote \"old\"]\n",
        client: |c| {
            track(c);
            c.git(&["remote", "rename", "origin", "up"]);
            c.git(&["config", "--unset", "branch.main.remote"]);
            c.git(&["config", "--unset", "branch.main.merge"]);
        },
    }

    // Local changes.
    changes_out_of_the_way: {
        client: |c| {
            track(c);
            write(c, "notes", "n\n");
            write(c, "added", "a\n");
            c.git(&["add", "added"]);
        },
    }
    // `git merge` takes a file that converts to its blob for unchanged.
    other_line_endings_in_the_way: {
        client: |c| {
            track(c);
            c.git(&["config", "core.autocrlf", "input"]);
            let file = c.path.join("dir/file");
            let text = std::fs::read_to_string(&file).expect("read the file");
            write(c, "dir/file", &text.replace('\n', "\r\n"));
        },
    }
    changes_in_the_way: { succeeds: [false, true],
        client: |c| { track(c); write(c, "dir/file", "changed\n"); },
    }
    untracked_file_in_the_way: { succeeds: [false, true],
        client: |c| { track(c); write(c, "c3", "mine\n"); },
    }
    untracked_file_that_is_removed: { succeeds: [false, true],
        client: |c| { track(c); c.git(&["rm", "-q", "--cached", "c2"]); },
    }
    ignored_file_in_the_way: {
        client: |c| {
            track(c);
            write(c, ".git/info/exclude", "c3\n");
            write(c, "c3", "ignored\n");
        },
        modes: &[Mode::Force],
    }
    unmerged_index: {
        client: |c| {
            track(c);
            let blob = |text: &str| {
                git::run_with(&c.path, &["hash-object", "-w", "--stdin"], text.as_bytes(), &[])
            };
            let (ours, theirs) = (blob("ours\n"), blob("theirs\n"));
            let entries = format!("100644 {ours} 2\tother\n100644 {theirs} 3\tother\n");
            git::run_with(&c.path, &["update-index", "--index-info"], entries.as_bytes(), &[]);
        },
        modes: &[Mode::Force],
    }

    // Fetches that fail.
    fetch_that_does_not_update_every_ref: { succeeds: [false, false],
        remote: "fetch = refs/heads/*:refs/remotes/origin/*\n",
        later: |s| {
            advance(s);
            s.git(&["update-ref", "refs/heads/topic", "topic~1"]);
            s.commit("refs/heads/topic", "t2");
        },
    }

    // What is removed after a merge.
    state_files_after_fast_forward: {
        client: |c| { track(c); state_files(c); },
    }
    state_files_up_to_date: {
        client: |c| { track(c); state_files(c); },
        later: |_| {},
    }
    state_files_unborn: {
        client: |c| { unborn(c); state_files(c); },
    }

    // Reflogs.
    reflog_of_orig_head: {
        client: |c| {
            track(c);
            c.git(&["config", "core.logAllRefUpdates", "always"]);
        },
    }
    reflog_of_unchanged_orig_head: {
        client: |c| {
            track(c);
            c.git(&["config", "core.logAllRefUpdates", "always"]);
            let id = c.id("HEAD");
            c.git(&["update-ref", "-m", "earlier", "ORIG_HEAD", &id]);
        },
    }
}

fn state_files(client: &Repo) {
    for name in [
        "MERGE_LABELS",
        "MERGE_MSG",
        "MERGE_MODE",
        "MERGE_RR",
        "SQUASH_MSG",
    ] {
        std::fs::write(client.git_dir.join(name), "x\n").expect("write it");
    }
}

/// Refusals that git makes too, before it fetches, compared with git.
#[test]
fn unmerged_index_is_refused() {
    check(&Scenario {
        name: "unmerged_index_is_refused",
        succeeds: [false, false],
        client: |c| {
            track(c);
            let id = c.id("HEAD:dir/file");
            let entries = format!("100644 {id} 2\tother\n100644 {id} 3\tother\n");
            git::run_with(
                &c.path,
                &["update-index", "--index-info"],
                entries.as_bytes(),
                &[],
            );
        },
        modes: &[Mode::Safe],
        ..Default::default()
    });
}

#[test]
fn merge_in_progress_is_refused() {
    check(&Scenario {
        name: "merge_in_progress_is_refused",
        succeeds: [false, false],
        client: |c| {
            track(c);
            let id = c.id("HEAD");
            std::fs::write(c.git_dir.join("MERGE_HEAD"), format!("{id}\n")).expect("write it");
        },
        modes: &[Mode::Safe],
        ..Default::default()
    });
}

/// Set up a client as [`run()`] does, and pull with gitperoxide alone.
fn pull_alone(
    client: impl FnOnce(&Repo),
    later: Step,
    mode: Mode,
    configure: impl FnOnce(pull::Prepare<'_>) -> pull::Prepare<'_>,
) -> (Result<pull::Outcome, pull::Error>, State, State) {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let server_repo = Repo::init(&dir.path().join("root/srv.git"), Format::Sha1, true);
    server_repo.commit("refs/heads/main", "c1");
    server_repo.commit("refs/heads/main", "c2");
    let server = Server::start(&dir.path().join("root"));
    let own = Repo::init(&dir.path().join("own"), Format::Sha1, false);
    own.configure(&format!(
        "[remote \"origin\"]\n\turl = {}\n{ALL}",
        server.url("srv.git")
    ));
    own.git(&["fetch", "--quiet", "origin"]);
    client(&own);
    later(&server_repo);
    let before = State::take(&own.path);
    let result = pull(&own.path, mode, configure);
    (result, before, State::take(&own.path))
}

/// Pull after `client` changed a client with [`track()`], which must be refused before fetching.
fn refused_before_fetch(client: Step, mode: Mode) -> String {
    match refused_before_fetching(client, mode) {
        pull::Error::Unsupported(what) => what,
        other => panic!("{other:?}"),
    }
}

/// Pull after `client` changed a client with [`track()`], which must fail before fetching.
fn refused_before_fetching(client: Step, mode: Mode) -> pull::Error {
    let tracked = |c: &Repo| {
        track(c);
        client(c);
    };
    let (result, before, after) = pull_alone(tracked, advance, mode, |prepare| prepare);
    assert_eq!(before, after);
    result.expect_err("refused")
}

#[test]
fn settings_are_refused_before_fetching() {
    let cases: [(Step, &str); 6] = [
        (
            |c| {
                c.git(&["config", "merge.verifySignatures", "true"]);
            },
            "merge.verifySignatures",
        ),
        (
            |c| {
                c.git(&["config", "branch.main.mergeOptions", "--no-ff"]);
            },
            "mergeOptions",
        ),
        (
            |c| {
                c.git(&["config", "pull.twohead", "custom"]);
            },
            "pull.twohead",
        ),
        (
            |c| {
                c.git(&["config", "merge.log", "-1"]);
            },
            "merge.log",
        ),
        (
            |c| {
                c.git(&["config", "pull.rebase", "bogus"]);
            },
            "pull.rebase",
        ),
        (
            |c| {
                c.git(&["checkout", "-q", "--detach"]);
                c.git(&["config", "branch.HEAD.mergeOptions", "--squash"]);
            },
            "mergeOptions",
        ),
    ];
    for (set, key) in cases {
        let what = refused_before_fetch(set, Mode::Safe);
        assert!(what.contains(key), "{key}: {what}");
    }
}

#[test]
fn hooks_are_refused_unless_skipped() {
    fn with_hook(c: &Repo) {
        let hooks = c.git_dir.join("hooks");
        std::fs::create_dir_all(&hooks).expect("create hooks");
        let path = hooks.join("post-merge");
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").expect("write the hook");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("make it executable");
        }
    }
    let what = refused_before_fetch(with_hook, Mode::Safe);
    assert!(what.contains("post-merge"), "{what}");
    let (result, _, after) = pull_alone(
        |c| {
            track(c);
            with_hook(c)
        },
        advance,
        Mode::Safe,
        |p| p.skip_hooks(true),
    );
    assert!(
        matches!(
            result,
            Ok(pull::Outcome {
                merge: pull::Merge::FastForward { .. },
                ..
            })
        ),
        "{result:?}"
    );
    assert!(after.snapshot.worktree.iter().any(|item| item.path == "c3"));
}

#[test]
fn remote_given_as_a_url_is_refused() {
    let what = refused_before_fetch(
        |c| {
            let url = c.git(&["config", "remote.origin.url"]);
            c.git(&["config", "branch.main.remote", &url]);
        },
        Mode::Safe,
    );
    assert!(what.contains("branch.main.remote"), "{what}");
}

#[test]
fn refspec_to_the_current_branch_is_refused() {
    let what = refused_before_fetch(
        |c| {
            c.git(&[
                "config",
                "--add",
                "remote.origin.fetch",
                "refs/heads/main:refs/heads/main",
            ]);
        },
        Mode::Force,
    );
    assert!(what.contains("refs/heads/main"), "{what}");
}

#[test]
fn ignored_files_in_the_way_are_refused() {
    let (result, before, after) = pull_alone(
        |c| {
            track(c);
            write(c, ".git/info/exclude", "c3\n");
            write(c, "c3", "ignored\n");
        },
        advance,
        Mode::Safe,
        |prepare| prepare,
    );
    assert!(
        matches!(result, Err(pull::Error::Checkout(_))),
        "{result:?}"
    );
    assert_eq!(before.snapshot.worktree, after.snapshot.worktree);
    assert_eq!(before.snapshot.index, after.snapshot.index);
    assert_eq!(before.snapshot.head, after.snapshot.head);
    // As with git, `ORIG_HEAD` is written before the checkout refuses.
    assert_eq!(
        after.orig_head,
        before
            .snapshot
            .head
            .split(' ')
            .nth(1)
            .map(|id| format!("{id}\n"))
    );
}

#[test]
fn diverged_histories_are_refused_with_force() {
    let (result, before, after) = pull_alone(
        |c| {
            track(c);
            c.commit("refs/heads/main", "l1");
            c.git(&["reset", "-q", "--hard"]);
        },
        advance,
        Mode::Force,
        |prepare| prepare,
    );
    assert!(
        matches!(result, Err(pull::Error::NotFastForward { .. })),
        "{result:?}"
    );
    assert_eq!(before.snapshot.worktree, after.snapshot.worktree);
    assert_eq!(before.snapshot.index, after.snapshot.index);
    assert_eq!(before.snapshot.head, after.snapshot.head);
}

/// Nothing may switch to another branch while the worktree is checked out. git locks `HEAD` only
/// after that.
#[test]
fn a_locked_head_stops_the_pull_before_the_checkout() {
    for mode in [Mode::Safe, Mode::Force] {
        let (result, before, after) = pull_alone(
            |client| {
                track(client);
                std::fs::write(client.git_dir.join("HEAD.lock"), "").expect("write the lock");
            },
            advance,
            mode,
            |prepare| prepare,
        );
        assert!(matches!(result, Err(pull::Error::Ref(_))), "{result:?}");
        assert_eq!(before.snapshot.worktree, after.snapshot.worktree);
        assert_eq!(before.snapshot.index, after.snapshot.index);
        assert_eq!(before.snapshot.head, after.snapshot.head);
        assert_eq!(before.orig_head, after.orig_head);
    }
}

#[test]
fn other_object_format_fails_in_the_fetch() {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let server_repo = Repo::init(&dir.path().join("root/srv.git"), Format::Sha256, true);
    server_repo.commit("refs/heads/main", "c1");
    let server = Server::start(&dir.path().join("root"));
    let [git, own] = ["git", "own"].map(|name| {
        let client = Repo::init(&dir.path().join(name), Format::Sha1, false);
        client.configure(&format!(
            "[remote \"origin\"]\n\turl = {}\n{ALL}",
            server.url("srv.git")
        ));
        unborn(&client);
        client
    });
    let (success, _) = git_pull(&git.path, Mode::Safe);
    let result = pull(&own.path, Mode::Safe, |prepare| prepare);
    assert!(
        matches!(
            result,
            Err(pull::Error::Fetch(
                gitperoxide::fetch::Error::ObjectFormatMismatch { .. }
            ))
        ),
        "{result:?}"
    );
    assert!(!success);
    assert_eq!(State::take(&git.path), State::take(&own.path));
}

#[test]
fn unborn_branch_with_an_annotated_tag_gets_its_commit() {
    let (result, before, after) = pull_alone(
        |c| {
            unborn(c);
            c.git(&["config", "branch.main.merge", "refs/tags/v1"]);
            c.git(&[
                "config",
                "--add",
                "remote.origin.fetch",
                "+refs/tags/*:refs/tags/*",
            ]);
        },
        |s| {
            s.git(&["tag", "-a", "-m", "v1", "v1", "main"]);
        },
        Mode::Safe,
        |prepare| prepare,
    );
    let Ok(pull::Outcome {
        merge: pull::Merge::Initial { new },
        ..
    }) = result
    else {
        panic!("{result:?}");
    };
    // The tag is made on the commit that the client fetched before as `origin/main`.
    let commit = before
        .snapshot
        .refs
        .lines()
        .find_map(|line| line.strip_suffix(" refs/remotes/origin/main"))
        .expect("origin/main");
    assert_eq!(new.to_string(), commit);
    assert!(
        after.snapshot.head.ends_with(commit),
        "{:?}",
        after.snapshot.head
    );
    assert!(
        after
            .snapshot
            .refs
            .contains(&format!("{commit} refs/heads/main"))
    );
}

#[test]
fn refusals_before_fetching() {
    let in_progress: [(Step, &str); 3] = [
        (
            |c| write(c, ".git/rebase-merge/head-name", "refs/heads/main\n"),
            "rebase",
        ),
        (
            |c| write(c, ".git/CHERRY_PICK_HEAD", &format!("{}\n", c.id("HEAD"))),
            "cherry-pick",
        ),
        (
            |c| write(c, ".git/MERGE_HEAD", &format!("{}\n", c.id("HEAD"))),
            "merge",
        ),
    ];
    for (mode, (set, what)) in [Mode::Safe, Mode::Force]
        .into_iter()
        .flat_map(|mode| in_progress.map(|case| (mode, case)))
    {
        let err = refused_before_fetching(set, mode);
        assert!(
            matches!(
                &err,
                pull::Error::Checkout(gitperoxide::checkout::Error::OperationInProgress(_))
            ) && format!("{err:?}")
                .to_lowercase()
                .replace('-', "")
                .contains(&what.replace('-', "")),
            "{what} {mode:?}: {err:?}"
        );
    }
    let unsupported: [(Step, &str); 6] = [
        (
            |c| write(c, ".git/AUTO_MERGE", &format!("{}\n", c.id("HEAD^{tree}"))),
            "AUTO_MERGE",
        ),
        (
            |c| write(c, ".git/MERGE_AUTOSTASH", &format!("{}\n", c.id("HEAD"))),
            "MERGE_AUTOSTASH",
        ),
        (
            |c| {
                c.git(&["config", "branch.main.remote", "."]);
            },
            "branch.main.remote",
        ),
        (
            |c| {
                c.git(&["config", "branch.main.remote", "nowhere"]);
            },
            "branch.main.remote",
        ),
        (
            |c| {
                c.git(&["config", "core.sparseCheckout", "true"]);
                write(c, ".git/info/sparse-checkout", "/c2\n");
            },
            "sparse",
        ),
        (
            |c| {
                c.git(&["config", "user.name", ""]);
            },
            "committer",
        ),
    ];
    for (set, what) in unsupported {
        for mode in [Mode::Safe, Mode::Force] {
            let err = refused_before_fetching(set, mode);
            assert!(
                format!("{err:?}").contains(what),
                "{what} {mode:?}: {err:?}"
            );
        }
    }
}

#[test]
fn gitlinks_with_submodule_recurse_are_refused_before_fetching() {
    for mode in [Mode::Safe, Mode::Force] {
        let err = refused_before_fetching(
            |c| {
                let id = c.id("HEAD");
                let info = format!("160000,{id},sub");
                c.git(&["update-index", "--add", "--cacheinfo", &info]);
                c.git(&["commit", "-q", "-m", "sub"]);
                c.git(&["config", "submodule.recurse", "true"]);
            },
            mode,
        );
        assert!(
            format!("{err:?}").contains("submodule"),
            "{mode:?}: {err:?}"
        );
    }
}

/// git's pull fetches with `--update-head-ok`, and so updates a branch that another worktree has
/// checked out, whose index and files then no longer match it. gitperoxide's fetch refuses.
#[test]
fn fetch_into_a_branch_of_another_worktree_is_refused() {
    let (result, before, after) = pull_alone(
        |c| {
            c.git(&[
                "config",
                "--add",
                "remote.origin.fetch",
                "+refs/heads/main:refs/heads/side",
            ]);
            c.git(&["fetch", "-q", "origin"]);
            track(c);
            let other = c.path.with_file_name("other");
            c.git(&[
                "worktree",
                "add",
                "-q",
                other.to_str().expect("UTF-8"),
                "side",
            ]);
        },
        advance,
        Mode::Safe,
        |prepare| prepare,
    );
    assert!(
        matches!(
            result,
            Err(pull::Error::Fetch(gitperoxide::fetch::Error::CheckedOut(_)))
        ),
        "{result:?}"
    );
    assert_eq!(after.fetch_head.as_deref(), Some(""));
    assert_eq!(before.snapshot.refs, after.snapshot.refs);
}

/// Only the `mergeOptions` of the branch that git's merge names apply: the current branch, or
/// `HEAD` where it is detached.
#[test]
fn merge_options_of_other_branches_are_ignored() {
    let on_branch = |c: &Repo| {
        track(c);
        c.git(&["config", "branch.HEAD.mergeOptions", "--squash"]);
    };
    let (result, ..) = pull_alone(on_branch, advance, Mode::Safe, |prepare| prepare);
    assert!(
        matches!(
            result,
            Ok(pull::Outcome {
                merge: pull::Merge::FastForward { .. },
                ..
            })
        ),
        "{result:?}"
    );
    let detached = |c: &Repo| {
        c.git(&[
            "config",
            "remote.origin.fetch",
            "+refs/heads/main:refs/remotes/origin/main",
        ]);
        c.git(&["checkout", "-q", "--detach", "origin/main"]);
        c.git(&["config", "branch.main.mergeOptions", "--squash"]);
    };
    let (result, ..) = pull_alone(detached, advance, Mode::Safe, |prepare| prepare);
    assert!(
        matches!(
            result,
            Ok(pull::Outcome {
                merge: pull::Merge::FastForward { .. },
                ..
            })
        ),
        "{result:?}"
    );
}

/// gix reads the boundary of a shallow repository again only if the time of its file is later.
#[test]
fn the_shallow_boundary_is_read_again_whatever_its_time() {
    gitperoxide_testsuite::tls::install_crypto_provider();
    let dir = tempfile::tempdir().expect("create temporary directory");
    let srv = Repo::init(&dir.path().join("root/srv.git"), Format::Sha1, true);
    for message in ["c1", "c2", "c3", "c4"] {
        srv.commit("refs/heads/main", message);
    }
    let server = Server::start(&dir.path().join("root"));
    let client = Repo::init(&dir.path().join("client"), Format::Sha1, false);
    let url = server.url("srv.git");
    client.configure(&format!("[remote \"origin\"]\n\turl = {url}\n{ALL}"));
    client.git(&["fetch", "--quiet", "--depth=1", "origin"]);
    track(&client);
    let shallow = client.git_dir.join("shallow");
    let time = std::fs::metadata(&shallow)
        .and_then(|data| data.modified())
        .expect("it is shallow");
    let repo = open(&client.path);
    assert!(repo.shallow_commits().expect("readable").is_some());

    // With the old boundary, `HEAD` is not in the history of what is merged.
    client.git(&["fetch", "--quiet", "--depth=3", "origin"]);
    client.git(&["reset", "-q", "--hard", "main~1"]);
    std::fs::File::options()
        .write(true)
        .open(&shallow)
        .and_then(|file| file.set_modified(time))
        .expect("set the time");
    pull::fast_forward(&repo, pull::Mode::Safe)
        .with_http_client(Box::new(|builder| Ok(builder.no_proxy())))
        .execute(&mut gix::progress::Discard, &AtomicBool::new(false))
        .expect("pulled");
    assert_eq!(client.id("HEAD"), srv.id("main"));
}

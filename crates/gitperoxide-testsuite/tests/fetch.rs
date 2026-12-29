//! Scenarios of fetches that are compared with `git fetch`, for all object formats and versions of
//! the protocol.

use std::path::Path;

use gitperoxide_testsuite::fetch::{Repo, Run, fetch, git_fetch, requests_since};
use gitperoxide_testsuite::git::{self, Format};
use gitperoxide_testsuite::server::Server;

/// The usual fetch refspec.
const ALL: &str = "fetch = +refs/heads/*:refs/remotes/origin/*\n";

type Step = fn(&Repo);

/// A server repository with `main` (two commits) and `topic` (one more on the first of them), and
/// clients that fetched from it.
struct Scenario {
    name: &'static str,
    /// What follows the `url` in `[remote "origin"]`.
    remote: &'static str,
    bare: bool,
    server: Step,
    /// Whether git fetched before the steps below.
    fetched: bool,
    /// Changes on the server after that.
    later: Step,
    /// Changes in the client after that.
    client: Step,
    /// Arguments for git that correspond to `prune`.
    prune: Option<bool>,
}

impl Default for Scenario {
    fn default() -> Self {
        Scenario {
            name: "",
            remote: ALL,
            bare: false,
            server: |_| {},
            fetched: true,
            later: |_| {},
            client: |_| {},
            prune: None,
        }
    }
}

fn build_server(dir: &Path, format: Format, scenario: &Scenario) -> Repo {
    let server = Repo::init(&dir.join("root/srv.git"), format, true);
    server.commit("refs/heads/main", "c1");
    server.git(&["branch", "topic", "main"]);
    server.commit("refs/heads/main", "c2");
    server.commit("refs/heads/topic", "t1");
    (scenario.server)(&server);
    server
}

fn check(scenario: &Scenario) {
    for format in Format::ALL {
        for version in ["2", "1", "0"] {
            let what = format!("{} ({}, v{version})", scenario.name, format.as_str());
            let [git, own] = run(scenario, format, version, &what);
            assert_same(&git, &own, &what);
        }
    }
}

/// Check that both left the same and made the same requests, except that gitperoxide may need fewer
/// POSTs: git goes on to ask what the remote has in common after it has named all it has.
fn assert_same(git: &Run, own: &Run, what: &str) {
    assert_eq!(
        (git.success, &git.state),
        (own.success, &own.state),
        "{what}"
    );
    let kinds = |run: &Run| {
        let mut requests = run.requests.clone();
        requests.dedup();
        requests
    };
    assert_eq!(kinds(git), kinds(own), "{what}");
    assert!(
        own.requests.len() <= git.requests.len(),
        "{what}: {:?}, {:?}",
        git.requests,
        own.requests
    );
}

fn run(scenario: &Scenario, format: Format, version: &str, what: &str) -> [Run; 2] {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let server_repo = build_server(dir.path(), format, scenario);
    let server = Server::start(&dir.path().join("root"));
    let clients = ["git", "own"].map(|name| {
        let path = dir.path().join(name).join("client");
        let client = Repo::init(&path, format, scenario.bare);
        client.configure(&format!(
            "[protocol]\nversion = {version}\n[remote \"origin\"]\nurl = {}\n{}",
            server.url("srv.git"),
            scenario.remote
        ));
        if scenario.fetched {
            client.git(&["fetch", "--quiet", "origin"]);
        }
        client
    });
    (scenario.later)(&server_repo);
    let [git, own] = clients;
    let before = server.requests().len();
    (scenario.client)(&git);
    let args: &[&str] = match scenario.prune {
        None => &[],
        Some(true) => &["--prune"],
        Some(false) => &["--no-prune"],
    };
    let (success, stderr) = git_fetch(&git.path, args, "origin");
    let git_run = Run {
        success,
        state: git.state(),
        requests: requests_since(&server, before),
    };

    let before = server.requests().len();
    (scenario.client)(&own);
    let result = fetch(&own.path, "origin", |prepare| match scenario.prune {
        Some(prune) => prepare.prune(prune),
        None => prepare,
    });
    let own_run = Run {
        success: result.as_ref().is_ok_and(|outcome| outcome.is_complete()),
        state: own.state(),
        requests: requests_since(&server, before),
    };
    if (git_run.success, &git_run.state) != (own_run.success, &own_run.state) {
        eprintln!("{what}\n{stderr}\n{result:#?}");
    }
    assert!(own.leftovers().is_empty(), "{what}: {:?}", own.leftovers());
    if own_run.success {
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

fn tag(repo: &Repo, name: &str, rev: &str) {
    repo.git(&["tag", name, rev]);
}

fn annotated(repo: &Repo, name: &str, rev: &str) {
    repo.git(&["tag", "-a", "-m", name, name, rev]);
}

scenarios! {
    // What is mapped.
    first_fetch: {
        fetched: false,
        server: |s| {
            tag(s, "light", "main");
            annotated(s, "annotated", "topic");
            s.git(&["update-ref", "refs/notes/n", "main"]);
        },
    }
    nothing_new: {}
    nothing_new_without_fetch_head: {
        client: |c| std::fs::remove_file(c.git_dir.join("FETCH_HEAD")).expect("remove it"),
    }
    branches_that_advanced_and_new_ones: {
        later: |s| {
            s.commit("refs/heads/main", "c3");
            s.commit("refs/heads/topic", "t2");
            s.git(&["branch", "dir/new", "main"]);
        },
    }
    long_histories: {
        server: |s| for n in 0..4 { s.commit("refs/heads/main", &format!("m{n}")); },
        later: |s| for n in 0..4 { s.commit("refs/heads/main", &format!("n{n}")); },
        client: |c| {
            c.git(&["branch", "--no-track", "mine", "origin/topic"]);
            for n in 0..40 { c.commit("refs/heads/mine", &format!("l{n}")); }
        },
    }
    unrelated_histories: {
        client: |c| { c.commit("refs/heads/other", "o1"); },
        later: |s| { s.commit("refs/heads/fresh", "f1"); },
    }
    rewound_with_force: {
        later: |s| { s.git(&["update-ref", "refs/heads/main", "main~1"]); },
    }
    rewound_without_force: {
        remote: "fetch = refs/heads/*:refs/remotes/origin/*\n",
        later: |s| {
            s.git(&["update-ref", "refs/heads/main", "main~1"]);
            s.commit("refs/heads/topic", "t2");
        },
    }
    diverged_without_force: {
        remote: "fetch = refs/heads/*:refs/remotes/origin/*\n",
        later: |s| {
            s.git(&["update-ref", "refs/heads/main", "main~1"]);
            s.commit("refs/heads/main", "other");
        },
    }
    negative_refspecs: {
        remote: "fetch = +refs/heads/*:refs/remotes/origin/*\nfetch = ^refs/heads/topic\n",
        later: |s| { s.commit("refs/heads/topic", "t2"); s.commit("refs/heads/main", "c3"); },
    }
    one_branch: {
        remote: "fetch = +refs/heads/main:refs/remotes/origin/main\n",
        later: |s| { s.commit("refs/heads/topic", "t2"); s.commit("refs/heads/main", "c3"); },
    }
    short_names: {
        remote: "fetch = main:remotes/origin/main\nfetch = topic:mine\nfetch = heads/topic\n",
        later: |s| { s.commit("refs/heads/topic", "t2"); },
    }
    short_names_prefer_tags: {
        remote: "fetch = main:refs/remotes/origin/main\n",
        fetched: false,
        server: |s| tag(s, "main", "topic"),
    }
    head_to_a_ref: {
        remote: "fetch = HEAD:refs/remotes/origin/default\nfetch = :refs/remotes/origin/empty\n",
        fetched: false,
    }
    missing_refs: {
        remote: "fetch = +refs/heads/gone:refs/remotes/origin/gone\n",
        fetched: false,
    }
    destinations_that_clash: {
        remote: "fetch = refs/heads/*:refs/x/*\nfetch = refs/tags/*:refs/x/*\n",
        fetched: false,
        server: |s| tag(s, "main", "topic"),
    }
    destinations_named_twice: {
        remote: "fetch = refs/heads/*:refs/x/*\nfetch = refs/heads/main:refs/x/main\n",
        fetched: false,
    }
    destinations_outside_refs: {
        remote: "fetch = refs/heads/*:x/*\nfetch = refs/heads/*:refs/remotes/o/*\n",
        fetched: false,
    }
    remotes_without_refspecs: {
        remote: "",
        fetched: false,
        server: |s| tag(s, "v1", "main"),
    }
    remotes_without_refspecs_that_advanced: {
        remote: "",
        later: |s| { s.commit("refs/heads/main", "c3"); },
    }
    refspecs_without_destinations: {
        remote: "fetch = refs/heads/main\nfetch = refs/heads/topic\n",
        fetched: false,
        server: |s| tag(s, "v1", "main"),
    }
    empty_remotes: {
        fetched: false,
        server: |s| {
            s.git(&["update-ref", "-d", "refs/heads/main"]);
            s.git(&["update-ref", "-d", "refs/heads/topic"]);
        },
    }
    empty_remotes_without_refspecs: {
        remote: "",
        fetched: false,
        server: |s| {
            s.git(&["update-ref", "-d", "refs/heads/main"]);
            s.git(&["update-ref", "-d", "refs/heads/topic"]);
        },
    }
    names_of_directories: {
        server: |s| { s.git(&["branch", "a", "main"]); },
        later: |s| {
            s.git(&["branch", "-D", "a"]);
            s.git(&["branch", "a/b", "main"]);
            s.commit("refs/heads/main", "c3");
        },
    }

    // What FETCH_HEAD marks.
    upstream_of_the_current_branch: {
        client: |c| c.configure(
            "[branch \"main\"]\nremote = origin\nmerge = refs/heads/topic\n"
        ),
    }
    upstream_by_a_short_name: {
        client: |c| c.configure("[branch \"main\"]\nremote = origin\nmerge = topic\n"),
    }
    several_upstreams: {
        client: |c| c.configure(
            "[branch \"main\"]\nremote = origin\nmerge = refs/heads/topic\n\
             merge = refs/heads/main\n"
        ),
    }
    upstream_at_another_remote: {
        client: |c| c.configure(
            "[remote \"o2\"]\nurl = x\n[branch \"main\"]\nremote = o2\nmerge = refs/heads/topic\n"
        ),
    }
    upstream_that_no_refspec_names: {
        remote: "fetch = refs/heads/main:refs/remotes/origin/main\n",
        client: |c| c.configure(
            "[branch \"main\"]\nremote = origin\nmerge = refs/heads/topic\n"
        ),
        later: |s| { s.commit("refs/heads/topic", "t2"); },
    }
    upstream_without_refspecs: {
        remote: "",
        fetched: false,
        client: |c| c.configure(
            "[branch \"main\"]\nremote = origin\nmerge = refs/heads/topic\n"
        ),
    }
    upstream_that_is_gone: {
        client: |c| c.configure("[branch \"main\"]\nremote = origin\nmerge = refs/heads/gone\n"),
    }
    upstream_with_a_detached_head: {
        client: |c| {
            c.configure("[branch \"main\"]\nremote = origin\nmerge = refs/heads/topic\n");
            c.git(&["checkout", "--quiet", "--detach", "origin/main"]);
        },
    }

    // Tags.
    tags_of_new_commits: {
        later: |s| {
            s.commit("refs/heads/main", "c3");
            tag(s, "light", "main");
            annotated(s, "annotated", "main~1");
            annotated(s, "nested", "annotated");
        },
    }
    tags_added_to_known_commits: {
        later: |s| { tag(s, "light", "main~1"); annotated(s, "annotated", "main"); },
    }
    tags_out_of_reach: {
        later: |s| {
            let commit = s.commit_on(None, "lonely");
            tag(s, "lonely", &commit);
        },
    }
    tags_that_changed: {
        server: |s| tag(s, "v1", "main"),
        later: |s| { s.git(&["tag", "-f", "v1", "topic"]); },
    }
    tags_that_changed_with_all_tags: {
        remote: "fetch = +refs/heads/*:refs/remotes/origin/*\ntagOpt = --tags\n",
        server: |s| tag(s, "v1", "main"),
        later: |s| { s.git(&["tag", "-f", "v1", "topic"]); },
    }
    tags_that_changed_with_a_forced_refspec: {
        remote: "fetch = +refs/tags/*:refs/tags/*\n",
        server: |s| tag(s, "v1", "main"),
        later: |s| { s.git(&["tag", "-f", "v1", "topic"]); },
    }
    all_tags: {
        remote: "fetch = +refs/heads/*:refs/remotes/origin/*\ntagOpt = --tags\n",
        later: |s| {
            let commit = s.commit_on(None, "lonely");
            tag(s, "lonely", &commit);
            s.git(&["tag", "of-a-tree", "main^{tree}"]);
        },
    }
    // git warns about the second one, and goes on with the first.
    tag_option_without_a_value: {
        remote: "fetch = +refs/heads/*:refs/remotes/origin/*\ntagOpt = --tags\ntagOpt\n",
        later: |s| {
            let commit = s.commit_on(None, "lonely");
            tag(s, "lonely", &commit);
        },
    }
    // git fails on it only where the remote has no setting of its own.
    follow_remote_head_without_a_value: {
        remote: "fetch = +refs/heads/*:refs/remotes/origin/*\nfollowRemoteHEAD = never\n\
                 [fetch]\nfollowRemoteHEAD\n",
    }
    // Without refspecs, git does not look at it.
    follow_remote_head_without_a_value_or_refspecs: {
        remote: "[fetch]\nfollowRemoteHEAD\n",
    }
    no_tags: {
        remote: "fetch = +refs/heads/*:refs/remotes/origin/*\ntagOpt = --no-tags\n",
        later: |s| { tag(s, "v1", "main"); s.commit("refs/heads/main", "c3"); },
    }
    tags_to_branches: {
        remote: "fetch = +refs/tags/*:refs/heads/*\n",
        fetched: false,
        server: |s| { tag(s, "light", "main"); annotated(s, "annotated", "main"); },
    }
    deleted_tags_come_back: {
        server: |s| tag(s, "v1", "main"),
        client: |c| { c.git(&["tag", "-d", "v1"]); },
    }

    // Pruning.
    gone_branches_stay: {
        later: |s| { s.git(&["branch", "-D", "topic"]); },
    }
    pruned_by_the_caller: {
        prune: Some(true),
        later: |s| { s.git(&["branch", "-D", "topic"]); s.commit("refs/heads/main", "c3"); },
    }
    pruned_by_the_remote: {
        remote: "fetch = +refs/heads/*:refs/remotes/origin/*\nprune = true\n",
        later: |s| { s.git(&["branch", "-D", "topic"]); },
        client: |c| c.configure("[fetch]\nprune = false\n"),
    }
    pruned_by_default: {
        later: |s| { s.git(&["branch", "-D", "topic"]); },
        client: |c| c.configure("[fetch]\nprune\n"),
    }
    not_pruned_by_the_caller: {
        prune: Some(false),
        later: |s| { s.git(&["branch", "-D", "topic"]); },
        client: |c| c.configure("[fetch]\nprune = true\n"),
    }
    pruned_refs_make_room: {
        prune: Some(true),
        server: |s| { s.git(&["branch", "a", "main"]); s.git(&["branch", "b/c", "main"]); },
        later: |s| {
            s.git(&["branch", "-D", "a", "b/c"]);
            s.git(&["branch", "a/b", "main"]);
            s.git(&["branch", "b", "main"]);
        },
    }
    pruning_packed_refs: {
        prune: Some(true),
        later: |s| { s.git(&["branch", "-D", "topic"]); },
        client: |c| { c.git(&["pack-refs", "--all"]); },
    }
    pruning_with_a_negative_refspec: {
        prune: Some(true),
        later: |s| { s.git(&["branch", "-D", "topic"]); },
        client: |c| c.configure("[remote \"origin\"]\nfetch = ^refs/heads/topic\n"),
    }
    pruning_leaves_symbolic_refs: {
        prune: Some(true),
        client: |c| {
            c.git(&["symbolic-ref", "refs/remotes/origin/alias", "refs/remotes/origin/main"]);
        },
    }
    pruning_tags: {
        remote: "fetch = +refs/heads/*:refs/remotes/origin/*\nprune = true\npruneTags = true\n",
        server: |s| { tag(s, "kept", "main"); tag(s, "gone", "main"); },
        later: |s| { s.git(&["tag", "-d", "gone"]); },
        client: |c| tag(c, "mine", "origin/main"),
    }
    pruning_tags_without_prune: {
        remote: "fetch = +refs/heads/*:refs/remotes/origin/*\npruneTags = true\n",
        server: |s| tag(s, "gone", "main"),
        later: |s| { s.git(&["tag", "-d", "gone"]); },
    }

    // The remote's HEAD.
    head_that_moved: {
        later: |s| { s.git(&["symbolic-ref", "HEAD", "refs/heads/topic"]); },
    }
    head_that_is_followed: {
        remote: "fetch = +refs/heads/*:refs/remotes/origin/*\nfollowRemoteHEAD = always\n",
        later: |s| { s.git(&["symbolic-ref", "HEAD", "refs/heads/topic"]); },
    }
    head_that_is_not_followed: {
        remote: "fetch = +refs/heads/*:refs/remotes/origin/*\nfollowRemoteHEAD = never\n",
        fetched: false,
    }
    head_that_is_only_warned_about: {
        remote: "fetch = +refs/heads/*:refs/remotes/origin/*\nfollowRemoteHEAD = warn\n",
        later: |s| { s.git(&["symbolic-ref", "HEAD", "refs/heads/topic"]); },
    }
    head_by_default_setting: {
        fetched: false,
        client: |c| c.configure("[fetch]\nfollowRemoteHEAD = never\n"),
    }
    head_that_is_detached: {
        fetched: false,
        server: |s| { s.git(&["update-ref", "--no-deref", "HEAD", "topic"]); },
    }
    head_to_a_branch_that_is_not_fetched: {
        remote: "fetch = +refs/heads/topic:refs/remotes/origin/topic\n",
        fetched: false,
    }

    // Branches that are in use.
    the_current_branch: {
        remote: "fetch = +refs/heads/*:refs/heads/*\n",
        fetched: false,
    }
    the_branch_of_another_worktree: {
        remote: "fetch = +refs/heads/topic:refs/heads/topic\n",
        client: |c| {
            c.git(&["worktree", "add", "--quiet", "../other", "topic"]);
        },
        later: |s| { s.commit("refs/heads/topic", "t2"); },
    }
    other_branches: {
        remote: "fetch = +refs/heads/topic:refs/heads/topic\n",
        later: |s| { s.commit("refs/heads/topic", "t2"); },
    }
    a_branch_being_rebased: {
        remote: "fetch = +refs/heads/topic:refs/heads/topic\n",
        client: |c| {
            std::fs::create_dir(c.git_dir.join("rebase-merge")).expect("create directory");
            std::fs::write(c.git_dir.join("rebase-merge/head-name"), "refs/heads/topic\n")
                .expect("write head-name");
        },
        later: |s| { s.commit("refs/heads/topic", "t2"); },
    }
    a_branch_being_bisected: {
        remote: "fetch = +refs/heads/topic:refs/heads/topic\n",
        client: |c| {
            std::fs::write(c.git_dir.join("BISECT_START"), "topic\n").expect("write it");
            std::fs::write(c.git_dir.join("BISECT_LOG"), "").expect("write it");
        },
    }
    branches_of_a_bare_repository: {
        remote: "fetch = +refs/heads/*:refs/heads/*\n",
        bare: true,
        later: |s| { s.commit("refs/heads/main", "c3"); },
        client: |c| c.configure("[core]\nlogAllRefUpdates = true\n"),
    }
    branches_of_a_bare_repository_without_reflogs: {
        remote: "fetch = +refs/heads/*:refs/heads/*\n",
        bare: true,
        later: |s| { s.commit("refs/heads/main", "c3"); },
    }

    // Objects that are missing here.
    refs_without_their_objects: {
        client: |c| {
            let commit = c.id("origin/main");
            c.remove_object(&commit);
        },
    }
    all_reflogs: {
        server: |s| tag(s, "v1", "main"),
        client: |c| c.configure("[core]\nlogAllRefUpdates = always\n"),
        later: |s| { tag(s, "v2", "main"); s.commit("refs/heads/main", "c3"); },
    }
    symbolic_destinations: {
        remote: "fetch = +refs/heads/main:refs/remotes/origin/alias\n",
        fetched: false,
        client: |c| {
            let commit = c.commit("refs/remotes/origin/real", "mine");
            assert!(!commit.is_empty());
            c.git(&["symbolic-ref", "refs/remotes/origin/alias", "refs/remotes/origin/real"]);
        },
    }

    // What is left of a worktree whose creation or removal was interrupted.
    worktrees_without_gitdir: {
        later: |s| { s.commit("refs/heads/main", "c3"); },
        client: |c| {
            std::fs::create_dir_all(c.git_dir.join("worktrees/left")).expect("create directory");
        },
    }
    worktrees_without_head: {
        later: |s| { s.commit("refs/heads/main", "c3"); },
        client: |c| {
            let dir = c.git_dir.join("worktrees/left");
            std::fs::create_dir_all(&dir).expect("create directory");
            std::fs::write(dir.join("gitdir"), "/nowhere/.git\n").expect("write gitdir");
        },
    }

    a_branch_called_head: {
        later: |s| { s.git(&["update-ref", "refs/heads/HEAD", "topic"]); },
    }
    ids_as_sources: {
        client: |c| {
            let refspec = format!("{}:refs/x/old", c.id("origin/main~1"));
            c.git(&["config", "--add", "remote.origin.fetch", &refspec]);
        },
    }
    skipping_negotiation: {
        later: |s| { s.commit("refs/heads/main", "c3"); },
        client: |c| {
            c.configure("[fetch]\nnegotiationAlgorithm = skipping\n");
            c.commit("refs/heads/mine", "l1");
        },
    }
    no_negotiation: {
        later: |s| { s.commit("refs/heads/main", "c3"); },
        client: |c| {
            c.configure("[fetch]\nnegotiationAlgorithm = noop\n");
            c.commit("refs/heads/mine", "l1");
        },
    }
    submodule_entries: {
        later: |s| {
            let entry = format!("160000 commit {}\tsub\n", "3".repeat(s.id("main").len()));
            let tree = git::run_with(&s.path, &["mktree", "--missing"], entry.as_bytes(), &[]);
            let commit = git::commit_tree(&s.path, tree.trim(), &[&s.id("main")], "sub");
            s.git(&["update-ref", "refs/heads/main", &commit]);
        },
    }
    a_branch_being_rebased_with_patches: {
        remote: "fetch = +refs/heads/topic:refs/heads/topic\n",
        client: |c| {
            std::fs::create_dir(c.git_dir.join("rebase-apply")).expect("create directory");
            std::fs::write(c.git_dir.join("rebase-apply/head-name"), "refs/heads/topic\n")
                .expect("write head-name");
        },
        later: |s| { s.commit("refs/heads/topic", "t2"); },
    }
    head_setting_of_the_remote_first: {
        remote: "fetch = +refs/heads/*:refs/remotes/origin/*\nfollowRemoteHEAD = always\n",
        client: |c| c.configure("[fetch]\nfollowRemoteHEAD = never\n"),
        later: |s| { s.git(&["symbolic-ref", "HEAD", "refs/heads/topic"]); },
    }
    head_setting_that_is_unknown: {
        remote: "fetch = +refs/heads/*:refs/remotes/origin/*\nfollowRemoteHEAD = bogus\n",
        client: |c| c.configure("[fetch]\nfollowRemoteHEAD = always\n"),
        later: |s| { s.git(&["symbolic-ref", "HEAD", "refs/heads/topic"]); },
    }
    head_that_is_warned_about_except_for_a_branch: {
        remote: "fetch = +refs/heads/*:refs/remotes/origin/*\n\
                 followRemoteHEAD = warn-if-not-main\n",
        later: |s| { s.git(&["symbolic-ref", "HEAD", "refs/heads/topic"]); },
    }
    tag_pruning_that_the_remote_turns_off: {
        remote: "fetch = +refs/heads/*:refs/remotes/origin/*\npruneTags = false\n",
        client: |c| {
            tag(c, "mine", "origin/main");
            c.configure("[fetch]\nprune = true\npruneTags = true\n");
        },
        later: |s| { s.git(&["branch", "-D", "topic"]); },
    }
    tag_pruning_without_refspecs: {
        remote: "",
        client: |c| {
            tag(c, "mine", "FETCH_HEAD");
            c.configure("[fetch]\nprune = true\npruneTags = true\n");
        },
        later: |s| tag(s, "v1", "main"),
    }
    objects_in_alternates: {
        later: |s| { s.commit("refs/heads/main", "c3"); },
        client: |c| {
            let other = c.path.parent().expect("a parent").join("other.git");
            let (from, to) = (git::shell_path(&c.path), git::shell_path(&other));
            git::run(&c.path, &["clone", "--quiet", "--bare", &from, &to]);
            let info = c.git_dir.join("objects/info");
            std::fs::create_dir_all(&info).expect("create directory");
            std::fs::write(info.join("alternates"), format!("{to}/objects\n")).expect("write it");
        },
    }
}

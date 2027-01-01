//! Fetches with refspecs of the caller, and from a URL: compared with `git fetch`, and where
//! gitperoxide does something else on purpose.

use gitperoxide::fetch::{Error, Outcome, Prepare, Rejection, Status};
use gitperoxide_testsuite::fetch::{Repo, fetch, fetch_url, requests_since};
use gitperoxide_testsuite::git::{self, Format};
use gitperoxide_testsuite::server::Server;

const ORIGIN: &str = "refs/remotes/origin";

#[derive(Clone, Copy, PartialEq)]
enum From {
    Origin,
    /// The URL of `origin`.
    Url,
    /// A URL that `insteadOf` rewrites to it.
    Short,
}

/// A fetch by git in one client and by gitperoxide in another one.
struct Scenario {
    name: &'static str,
    from: From,
    /// What to fetch. `{topic}` stands for the id of that branch.
    refspecs: &'static [&'static str],
    prune: bool,
    /// What follows the `url` in `[remote "origin"]`.
    remote: &'static str,
    /// More configuration. `{url}` stands for the URL of the server.
    config: &'static str,
    /// Changes of the server before the client is made.
    server: fn(&Repo),
    /// Whether git fetched from `origin` before the steps below.
    fetched: bool,
    /// Changes of the server after that.
    later: fn(&Repo),
    /// Changes of the client after that.
    client: fn(&Repo),
}

impl Default for Scenario {
    fn default() -> Self {
        Scenario {
            name: "",
            from: From::Origin,
            refspecs: &[],
            prune: false,
            remote: "fetch = +refs/heads/*:refs/remotes/origin/*\n",
            config: "",
            server: |_| {},
            fetched: false,
            later: |_| {},
            client: |_| {},
        }
    }
}

/// A server with `main` (two commits), and `topic` (one more on the first of them).
fn build_server(dir: &std::path::Path, format: Format) -> Repo {
    let server = Repo::init(&dir.join("root/srv.git"), format, true);
    server.commit("refs/heads/main", "c1");
    server.git(&["branch", "topic", "main"]);
    server.commit("refs/heads/main", "c2");
    server.commit("refs/heads/topic", "t1");
    server.configure("[uploadpack]\nallowAnySHA1InWant = true\n");
    server
}

fn check(scenario: &Scenario) {
    for (format, version) in [(Format::Sha1, "2"), (Format::Sha256, "0")] {
        let what = format!("{} ({}, v{version})", scenario.name, format.as_str());
        let dir = tempfile::tempdir().expect("create temporary directory");
        let srv = build_server(dir.path(), format);
        (scenario.server)(&srv);
        let server = Server::start(&dir.path().join("root"));
        let url = server.url("srv.git");
        let [git, own] = ["git", "own"].map(|name| {
            let client = Repo::init(&dir.path().join(name).join("client"), format, false);
            client.configure(&format!(
                "[protocol]\nversion = {version}\n[url \"{url}\"]\ninsteadOf = short:srv\n\
                 [remote \"origin\"]\nurl = {url}\n{}{}",
                scenario.remote,
                scenario.config.replace("{url}", &url)
            ));
            if scenario.fetched {
                client.git(&["fetch", "--quiet", "origin"]);
            }
            client
        });
        (scenario.later)(&srv);
        for client in [&git, &own] {
            (scenario.client)(client);
        }
        let topic = git::rev_parse(&srv.path, "refs/heads/topic").unwrap_or_default();
        let refspecs: Vec<String> = scenario
            .refspecs
            .iter()
            .map(|refspec| refspec.replace("{topic}", &topic))
            .collect();

        let mut args = vec!["fetch"];
        if scenario.prune {
            args.push("--prune");
        }
        args.push(match scenario.from {
            From::Origin => "origin",
            From::Url => &url,
            From::Short => "short:srv",
        });
        args.extend(refspecs.iter().map(String::as_str));
        let before = server.requests().len();
        let out = git::output(&git.path, &args);
        let git_requests = requests_since(&server, before);

        let before = server.requests().len();
        let result = match scenario.from {
            From::Origin => fetch(&own.path, "origin", |prepare| {
                adjust(prepare, &refspecs, scenario.prune)
            }),
            From::Url => fetch_url(&own.path, &url, |prepare| {
                adjust(prepare, &refspecs, scenario.prune)
            }),
            From::Short => fetch_url(&own.path, "short:srv", |prepare| {
                adjust(prepare, &refspecs, scenario.prune)
            }),
        };
        let own_requests = requests_since(&server, before);
        let success = result.as_ref().is_ok_and(Outcome::is_complete);
        assert_eq!(
            (success, own.state()),
            (out.status.success(), git.state()),
            "{what}\n{}\n{result:#?}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(own_requests.len() <= git_requests.len(), "{what}");
        assert!(own.leftovers().is_empty(), "{what}");
    }
}

fn adjust<'repo>(prepare: Prepare<'repo>, refspecs: &[String], prune: bool) -> Prepare<'repo> {
    let prepare = prepare.refspecs(refspecs.iter().map(String::as_str));
    if prune { prepare.prune(true) } else { prepare }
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

/// Give the server only these packed refs, whose names may differ only in case.
fn pack_refs(srv: &Repo, names: &[&str]) {
    let id = srv.id("main");
    let mut names = names.to_vec();
    names.sort_unstable();
    let lines: String = names.iter().map(|name| format!("{id} {name}\n")).collect();
    std::fs::remove_dir_all(srv.git_dir.join("refs/heads")).expect("remove loose refs");
    std::fs::create_dir(srv.git_dir.join("refs/heads")).expect("create directory");
    std::fs::write(
        srv.git_dir.join("packed-refs"),
        format!("# pack-refs with: sorted \n{lines}"),
    )
    .expect("write packed refs");
}

scenarios! {
    // What is fetched and where it is stored.
    names: { refspecs: &["main"] }
    names_of_what_is_there_already: { refspecs: &["main", "topic"], fetched: true }
    names_given_twice: { refspecs: &["main", "main"] }
    names_that_advanced: {
        refspecs: &["main"],
        fetched: true,
        later: |s| {
            s.commit("refs/heads/main", "c3");
            s.commit("refs/heads/topic", "t2");
            s.git(&["tag", "v1", "main"]);
        },
    }
    names_with_destinations: {
        refspecs: &["main:refs/x/main", "topic:mine", "HEAD:tags/head"],
        server: |s| { s.git(&["tag", "-a", "-m", "v1", "v1", "main"]); },
    }
    names_of_tags_come_before_branches: {
        refspecs: &["topic:refs/x/topic"],
        server: |s| { s.git(&["tag", "topic", "main"]); },
    }
    names_in_the_settings_are_looked_up_in_what_is_fetched: {
        refspecs: &["refs/heads/topic"],
        remote: "fetch = topic:refs/x/t\nfetch = main:refs/x/m\n",
        server: |s| { s.git(&["tag", "topic", "main"]); },
    }
    patterns: {
        refspecs: &["refs/heads/*:refs/x/*"],
        server: |s| { s.git(&["tag", "v1", "main"]); },
    }
    patterns_for_everything: {
        refspecs: &["*:*"],
        server: |s| { s.git(&["tag", "v1", "main"]); },
        client: |c| { c.git(&["symbolic-ref", "HEAD", "refs/heads/work"]); },
    }
    negative_refspecs: { refspecs: &["refs/heads/*:refs/x/*", "^refs/heads/topic"] }
    negative_refspecs_alone: { refspecs: &["^refs/heads/topic"], fetched: true }
    negative_refspecs_come_before_clashes: {
        refspecs: &["main:refs/x/a", "topic:refs/x/a", "^refs/heads/topic"],
    }
    object_ids: { refspecs: &["{topic}"] }
    object_ids_with_destinations: { refspecs: &["{topic}:refs/heads/by-id"] }
    empty_sources: { refspecs: &[":refs/x/head", "@"] }
    empty_destinations: { refspecs: &["main:"] }
    no_refspecs: { refspecs: &[], fetched: true }
    missing_refs: { refspecs: &["main:refs/x/main", "gone"], fetched: true }
    remotes_without_refspecs: { refspecs: &["topic"], remote: "" }
    settings_without_destinations: {
        refspecs: &["main"],
        remote: "fetch = main\nfetch = topic\n",
    }
    all_tags: {
        refspecs: &["topic"],
        remote: "fetch = +refs/heads/*:refs/remotes/origin/*\n\
                 fetch = refs/tags/*:refs/x/*\ntagOpt = --tags\n",
        server: |s| { s.git(&["tag", "v1", "main"]); },
    }
    no_tags: {
        refspecs: &["refs/heads/main:refs/x/main"],
        remote: "fetch = +refs/heads/*:refs/remotes/origin/*\ntagOpt = --no-tags\n",
        server: |s| { s.git(&["tag", "v1", "main"]); },
    }
    the_upstream_is_not_used: {
        refspecs: &["main"],
        config: "[branch \"main\"]\nremote = origin\nmerge = refs/heads/topic\n",
    }

    // Updates that are not fast-forwards.
    rewound_with_force_in_the_settings: {
        refspecs: &["main", "main:refs/x/main"],
        fetched: true,
        client: |c| { c.git(&["update-ref", "refs/x/main", "origin/main"]); },
        later: |s| { s.git(&["update-ref", "refs/heads/main", "main~1"]); },
    }
    rewound_with_force_given: {
        refspecs: &["+main:refs/x/main"],
        remote: "fetch = refs/heads/*:refs/remotes/origin/*\n",
        fetched: true,
        client: |c| { c.git(&["update-ref", "refs/x/main", "origin/main"]); },
        later: |s| { s.git(&["update-ref", "refs/heads/main", "main~1"]); },
    }
    force_is_that_of_the_refspec_given: {
        refspecs: &["main:refs/remotes/origin/main"],
        fetched: true,
        later: |s| { s.git(&["update-ref", "refs/heads/main", "main~1"]); },
    }

    // Several refs stored as the same one.
    given_before_tracking: { refspecs: &["main:refs/remotes/origin/topic", "topic"] }
    patterns_without_destinations: { refspecs: &["main", "refs/heads/*"], fetched: true }
    given_in_the_place_of_two_tracked: {
        refspecs: &["main", "topic", "refs/tags/v:refs/x/a"],
        remote: "fetch = main:refs/x/a\nfetch = topic:refs/x/a\n",
        server: |s| { s.git(&["tag", "v", "main"]); },
    }
    two_given: { refspecs: &["main:refs/x/a", "topic:refs/x/a"] }
    two_tracked: {
        refspecs: &["main", "topic"],
        remote: "fetch = main:refs/x/a\nfetch = topic:refs/x/a\n",
    }
    given_and_all_tags: {
        refspecs: &["main:refs/tags/v"],
        remote: "tagOpt = --tags\n",
        server: |s| { s.git(&["tag", "v", "topic"]); },
    }

    // One a directory of the other.
    directories_given_and_tracked: { refspecs: &["main:refs/remotes/origin"] }
    directories_given: { refspecs: &["main:refs/x/a", "topic:refs/x/a/b", "main:refs/x/a/b/c"] }
    directories_in_the_settings: {
        remote: "fetch = main:refs/x/a\nfetch = topic:refs/x/a/b\n",
    }
    directories_that_are_there: {
        refspecs: &["main:refs/x/a", "topic:refs/x/a/b"],
        fetched: true,
        client: |c| { c.git(&["update-ref", "refs/x/a", "origin/topic"]); },
    }
    directories_of_tags: {
        refspecs: &["main:refs/tags/v"],
        server: |s| { s.git(&["tag", "v/1", "main"]); },
    }
    directories_of_tags_received_later: {
        refspecs: &["main:refs/tags/v"],
        // The remote sends the commit, so that this tag is found only after that.
        server: |s| { s.git(&["tag", "-a", "-m", "v", "v/1", "main~1"]); },
    }
    directories_where_the_deepest_is_no_commit: {
        refspecs: &[
            "main:refs/heads/a", "topic:refs/heads/a/b", "refs/blob:refs/heads/a/b/c",
        ],
        server: |s| {
            let blob = s.git(&["rev-parse", "main:dir/file"]);
            s.git(&["update-ref", "refs/blob", blob.trim()]);
        },
    }
    directories_in_another_case: {
        refspecs: &["main:refs/x/A", "topic:refs/x/a/b"],
        config: "[core]\nignoreCase = true\n",
    }
    directories_of_what_symbolic_refs_lead_to: {
        refspecs: &["main:refs/x/link", "topic:refs/x/t/b"],
        client: |c| { c.git(&["symbolic-ref", "refs/x/link", "refs/x/t"]); },
    }
    directories_of_what_is_no_commit: {
        refspecs: &["main:refs/heads/a", "refs/blob:refs/heads/a/b"],
        server: |s| {
            let blob = s.git(&["rev-parse", "main:dir/file"]);
            s.git(&["update-ref", "refs/blob", blob.trim()]);
        },
    }
    directories_without_clashes_keep_their_spelling: {
        refspecs: &["refs/heads/*:refs/x/*"],
        server: |s| pack_refs(
            s,
            &["refs/heads/main", "refs/heads/Feature/a", "refs/heads/feature/b/c"],
        ),
    }

    // Settings that count less or not at all.
    prune_for_names: {
        refspecs: &["main"],
        prune: true,
        fetched: true,
        client: |c| { c.git(&["update-ref", "refs/remotes/origin/gone", "origin/main"]); },
    }
    prune_for_patterns: {
        refspecs: &["refs/heads/*:refs/x/*"],
        prune: true,
        fetched: true,
        client: |c| for name in ["refs/remotes/origin/gone", "refs/x/gone"] {
            c.git(&["update-ref", name, "origin/main"]);
        },
    }
    pruned_tags_that_the_remote_has: {
        refspecs: &["refs/heads/*:refs/tags/*"],
        prune: true,
        server: |s| for (tag, rev) in [("v1", "main"), ("v2", "main"), ("v3", "topic")] {
            s.git(&["tag", tag, rev]);
        },
        fetched: true,
        later: |s| {
            s.git(&["tag", "--delete", "v3"]);
            s.git(&["tag", "--force", "v2", "topic"]);
        },
    }
    prune_tags_is_not_used: {
        refspecs: &["main"],
        config: "[fetch]\nprune = true\npruneTags = true\n",
        fetched: true,
        client: |c| { c.git(&["tag", "mine", "origin/main"]); },
    }
    the_remote_head_is_not_followed: {
        refspecs: &["refs/heads/*:refs/remotes/origin/*"],
        remote: "fetch = +refs/heads/*:refs/remotes/origin/*\nfollowRemoteHEAD = always\n",
    }
    a_remote_head_without_a_value: {
        refspecs: &["main"],
        config: "[fetch]\nfollowRemoteHEAD\n",
    }

    // From a URL.
    url: { from: From::Url, server: |s| { s.git(&["tag", "v1", "main"]); } }
    url_of_a_remote_that_was_fetched: {
        from: From::Url,
        fetched: true,
        later: |s| { s.commit("refs/heads/main", "c3"); },
    }
    url_that_is_rewritten: { from: From::Short, refspecs: &["topic"] }
    url_with_names: { from: From::Url, refspecs: &["topic", "main"] }
    url_with_destinations: {
        from: From::Url,
        refspecs: &["topic:refs/x/topic"],
        server: |s| { s.git(&["tag", "v1", "topic"]); },
    }
    url_with_patterns_and_prune: {
        from: From::Url,
        refspecs: &["refs/heads/*:refs/remotes/origin/*"],
        prune: true,
        fetched: true,
        client: |c| { c.git(&["update-ref", "refs/remotes/origin/gone", "origin/main"]); },
    }
    url_and_the_remote_head: {
        from: From::Url,
        refspecs: &["refs/heads/*:refs/remotes/origin/*"],
        config: "[fetch]\nfollowRemoteHEAD = always\n",
    }
    url_and_a_remote_head_without_a_value: {
        from: From::Url,
        config: "[fetch]\nfollowRemoteHEAD\n",
    }
    url_and_prune_tags: {
        from: From::Url,
        config: "[fetch]\npruneTags = true\n",
        server: |s| { s.git(&["tag", "v1", "main"]); },
        fetched: true,
        client: |c| { c.git(&["tag", "mine", "origin/main"]); },
    }
    url_and_prune_tags_with_prune: {
        from: From::Url,
        config: "[fetch]\npruneTags = true\nprune = true\n",
        server: |s| { s.git(&["tag", "v1", "main"]); },
        fetched: true,
        client: |c| { c.git(&["tag", "mine", "origin/main"]); },
    }
    url_and_prune_tags_with_names: {
        from: From::Url,
        refspecs: &["HEAD"],
        config: "[fetch]\npruneTags = true\nprune = true\n",
        server: |s| { s.git(&["tag", "v1", "main"]); },
        fetched: true,
        client: |c| { c.git(&["tag", "mine", "origin/main"]); },
    }
    url_as_the_upstream: {
        from: From::Url,
        config: "[branch \"main\"]\nremote = {url}\nmerge = refs/heads/topic\n",
    }
    url_as_the_upstream_before_rewriting: {
        from: From::Short,
        config: "[branch \"main\"]\nremote = short:srv\nmerge = refs/heads/topic\n",
    }
    url_as_the_upstream_in_another_spelling: {
        from: From::Short,
        config: "[branch \"main\"]\nremote = {url}\nmerge = refs/heads/topic\n",
    }
    url_as_the_upstream_that_is_gone: {
        from: From::Url,
        config: "[branch \"main\"]\nremote = {url}\nmerge = refs/heads/gone\n",
    }
    url_as_the_upstream_and_prune_tags: {
        from: From::Url,
        config: "[fetch]\npruneTags = true\n\
                 [branch \"main\"]\nremote = {url}\nmerge = refs/heads/topic\n",
        server: |s| { s.git(&["tag", "v1", "main"]); },
    }
    url_of_an_empty_repository: {
        from: From::Url,
        server: |s| for name in ["refs/heads/main", "refs/heads/topic"] {
            s.git(&["update-ref", "-d", name]);
        },
    }
}

/// A server, and a client that fetched from it.
struct Fixture {
    _dir: tempfile::TempDir,
    server: Server,
    srv: Repo,
    client: Repo,
}

impl Fixture {
    fn new(remote: &str) -> Fixture {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let srv = build_server(dir.path(), Format::Sha1);
        let server = Server::start(&dir.path().join("root"));
        let client = Repo::init(&dir.path().join("client"), Format::Sha1, false);
        client.configure(&format!(
            "[remote \"origin\"]\nurl = {}\n\
             fetch = +refs/heads/*:refs/remotes/origin/*\n{remote}",
            server.url("srv.git")
        ));
        client.git(&["fetch", "--quiet", "origin"]);
        Fixture {
            _dir: dir,
            server,
            srv,
            client,
        }
    }

    fn fetch(&self, refspecs: &[&str]) -> Result<Outcome, Error> {
        fetch(&self.client.path, "origin", |prepare| {
            prepare.refspecs(refspecs.iter().copied())
        })
    }

    fn value(&self, name: &str) -> Option<String> {
        git::rev_parse(&self.client.path, name)
    }
}

/// The refs of the remote with where each was stored and whether it is to be merged.
fn stored(outcome: &Outcome) -> Vec<(String, Option<String>, bool)> {
    outcome
        .refs
        .iter()
        .map(|entry| {
            let local = entry.local_ref.as_ref().map(|name| name.to_string());
            (entry.remote_ref.to_string(), local, entry.for_merge)
        })
        .collect()
}

#[test]
fn outcomes_tell_every_place_where_a_ref_is_stored() {
    let f = Fixture::new("");
    f.srv.commit("refs/heads/main", "c3");
    let outcome = f
        .fetch(&["main:refs/heads/mine", "topic"])
        .expect("fetched");
    let main = "refs/heads/main".to_owned();
    let topic = "refs/heads/topic".to_owned();
    assert_eq!(
        stored(&outcome),
        [
            (main.clone(), Some("refs/heads/mine".into()), true),
            (topic.clone(), None, true),
            (main, Some(format!("{ORIGIN}/main")), false),
            (topic, Some(format!("{ORIGIN}/topic")), false),
        ]
    );
    assert!(matches!(outcome.refs[0].status, Status::New));
    assert!(matches!(outcome.refs[2].status, Status::FastForward));

    // Refspecs of the settings without a destination store nothing.
    f.client
        .git(&["config", "remote.origin.fetch", "refs/heads/main"]);
    let outcome = f.fetch(&["main"]).expect("fetched");
    assert_eq!(stored(&outcome).len(), 1);
}

#[test]
fn what_cannot_be_stored_in_one_place_is_in_the_other() {
    let f = Fixture::new("");
    f.client.git(&["update-ref", "refs/x/main", "origin/topic"]);
    let main = f.srv.commit("refs/heads/main", "c3");
    let outcome = f.fetch(&["main:refs/x/main"]).expect("fetched");
    assert!(!outcome.is_complete());
    assert!(matches!(
        outcome.refs[0].status,
        Status::Rejected(Rejection::NonFastForward)
    ));
    assert_eq!(f.value("origin/main"), Some(main));
}

#[test]
fn negative_refspecs_of_the_settings_keep_refs_from_being_tracked() {
    let f = Fixture::new("fetch = ^refs/heads/main\n");
    f.client
        .git(&["update-ref", "-d", "refs/remotes/origin/main"]);
    let outcome = f.fetch(&["main", "topic"]).expect("fetched");
    assert!(outcome.is_complete());
    assert_eq!(f.value("origin/main"), None);
    assert!(stored(&outcome).contains(&("refs/heads/main".into(), None, true)));
}

#[test]
fn object_ids_of_the_settings_are_fetched_only_if_given() {
    let f = Fixture::new("");
    let id = f.srv.commit("refs/other", "o1");
    f.client.git(&[
        "config",
        "--add",
        "remote.origin.fetch",
        &format!("{id}:refs/y/id"),
    ]);
    f.fetch(&["main"]).expect("fetched");
    assert_eq!(f.value("refs/y/id"), None);
    f.fetch(&[&id.to_uppercase()]).expect("fetched");
    assert_eq!(f.value("refs/y/id"), Some(id));
}

#[test]
fn urls_that_are_names_of_remotes_are_fetched_from() {
    let f = Fixture::new("");
    let url = f.server.url("srv.git");
    f.client.configure(&format!(
        "[remote \"{url}\"]\nurl = http://127.0.0.1:1/other\ntagOpt = --tags\nprune = true\n\
         fetch = +refs/heads/*:refs/remotes/named/*\n"
    ));
    f.srv.git(&["tag", "v1", "main"]);
    let outcome = fetch_url(&f.client.path, &url, |prepare| prepare).expect("fetched");
    assert_eq!(stored(&outcome), [("HEAD".into(), None, true)]);
    assert_eq!(f.value("refs/tags/v1"), None);
    assert_eq!(f.value("refs/remotes/named/main"), None);
}

#[test]
fn given_destinations_come_before_tags_that_follow() {
    let f = Fixture::new("");
    f.srv.git(&["tag", "v1", "topic"]);
    let outcome = f.fetch(&["main:refs/tags/v1", "topic"]).expect("fetched");
    assert!(outcome.is_complete());
    assert_eq!(f.value("refs/tags/v1"), Some(f.srv.id("main")));
}

#[test]
fn symbolic_destinations_are_followed() {
    let f = Fixture::new("");
    let symbolic = format!("{ORIGIN}/main");
    f.client.git(&["symbolic-ref", "refs/x/link", &symbolic]);
    f.srv.commit("refs/heads/main", "c3");
    let outcome = f.fetch(&["main:refs/x/link"]).expect("fetched");
    assert!(outcome.is_complete(), "{outcome:#?}");
    assert_eq!(f.value("origin/main"), Some(f.srv.id("main")));
    assert_eq!(
        f.client.git(&["symbolic-ref", "refs/x/link"]).trim(),
        symbolic
    );
}

#[test]
fn what_is_stored_is_not_pruned() {
    let f = Fixture::new("");
    // The pattern given would prune `origin/main`, which the settings store.
    f.client.git(&[
        "config",
        "--replace-all",
        "remote.origin.fetch",
        "+refs/heads/*:refs/remotes/all/heads/*",
    ]);
    f.client
        .git(&["update-ref", "refs/remotes/all/heads/main", "origin/topic"]);
    f.client
        .git(&["update-ref", "refs/remotes/all/gone", "origin/topic"]);
    let outcome = fetch(&f.client.path, "origin", |prepare| {
        prepare
            .refspecs(["main", "refs/heads/x/*:refs/remotes/all/*"])
            .prune(true)
    })
    .expect("fetched");
    let pruned: Vec<_> = outcome.pruned.iter().map(|r| r.name.to_string()).collect();
    assert_eq!(pruned, ["refs/remotes/all/gone"]);
    assert_eq!(
        f.value("refs/remotes/all/heads/main"),
        Some(f.srv.id("main"))
    );
}

#[test]
fn packed_refs_that_are_directories_of_others_stay() {
    let f = Fixture::new("");
    f.client.git(&["update-ref", "refs/x/a", "origin/main~1"]);
    f.client.git(&["pack-refs", "--all"]);
    let outcome = f
        .fetch(&["main:refs/x/a", "topic:refs/x/a/b"])
        .expect("fetched");
    assert!(matches!(outcome.refs[0].status, Status::FastForward));
    assert!(matches!(
        outcome.refs[1].status,
        Status::Rejected(Rejection::NameConflict)
    ));
}

#[test]
fn branches_that_are_checked_out_are_not_tracked_into() {
    let f = Fixture::new("");
    f.client.git(&[
        "checkout",
        "--quiet",
        "--no-track",
        "-b",
        "work",
        "origin/main",
    ]);
    f.client.git(&[
        "config",
        "--add",
        "remote.origin.fetch",
        "refs/heads/main:refs/heads/work",
    ]);
    f.srv.commit("refs/heads/main", "c3");
    let refs = git::refs(&f.client.path);
    let result = f.fetch(&["main"]);
    assert!(
        matches!(&result, Err(Error::CheckedOut(name)) if name == "refs/heads/work"),
        "{result:?}"
    );
    assert_eq!(git::refs(&f.client.path), refs);
    assert!(f.fetch(&["topic"]).expect("fetched").is_complete());
}

#[test]
fn invalid_refspecs_change_nothing_and_are_not_shown() {
    let f = Fixture::new("");
    let (state, requests) = (f.client.state(), f.server.requests().len());
    for text in [
        "refs/heads/*",
        "refs/heads/*:x/*",
        "tag v1",
        "https://user:SECRET@h/r",
    ] {
        let err = f.fetch(&["main", text]).expect_err(text);
        assert!(matches!(err, Error::InvalidRefspec { index: 1 }), "{err:?}");
        assert!(!format!("{err} {err:?}").contains("SECRET"));
    }
    assert_eq!(f.client.state(), state);
    assert_eq!(f.server.requests().len(), requests);
}

#[test]
fn urls_given_as_refspecs_are_not_shown() {
    let f = Fixture::new("");
    for text in [
        "SECRET@h:org/repo",
        "user:SECRET@h/r",
        "SECRET:x-oauth-basic@h/r",
    ] {
        let err = f.fetch(&[text]).expect_err(text);
        assert!(matches!(err, Error::RefMap(_)), "{err:?}");
        assert!(!format!("{err} {err:?}").contains("SECRET"), "{err:?}");
    }
    let clash = ["main:SECRET@h/r", "topic:SECRET@h/r"];
    let err = f.fetch(&clash).expect_err("two are stored as one");
    assert!(!format!("{err} {err:?}").contains("SECRET"), "{err:?}");
    let err = f.fetch(&["gone:refs/x/gone"]).expect_err("no such ref");
    assert_eq!(err.to_string(), "the remote has no ref 'gone'");

    let url = f.server.url("srv.git").replace("://", "://user:SECRET@");
    let err = fetch_url(&f.client.path, &url, |prepare| prepare).expect_err("a user name");
    assert!(matches!(err, Error::Unsupported(_)), "{err:?}");
    assert!(!format!("{err} {err:?}").contains("SECRET"), "{err:?}");
}

#[test]
fn urls_that_cannot_be_used_are_refused() {
    let f = Fixture::new("");
    let state = f.client.state();
    for url in ["", "../srv.git", "ssh://h/r"] {
        fetch_url(&f.client.path, url, |prepare| prepare).expect_err(url);
    }
    assert_eq!(f.client.state(), state);
}

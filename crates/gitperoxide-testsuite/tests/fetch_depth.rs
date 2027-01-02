//! Fetches that limit or extend the history: compared with `git fetch`, and where gitperoxide does
//! something else on purpose.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gitperoxide::fetch::{Depth, Error, Outcome, Prepare, Status};
use gitperoxide::gix;
use gitperoxide_testsuite::driver::open;
use gitperoxide_testsuite::fetch::{Repo, State, fetch, fetch_url, git_fetch, pack};
use gitperoxide_testsuite::git::{self, Format};
use gitperoxide_testsuite::server::{OnFetch, Server, packfile};

const VERSIONS: [&str; 3] = ["0", "1", "2"];
const MAIN: &str = "refs/remotes/origin/main";
const TOPIC: &str = "refs/remotes/origin/topic";

fn commits(n: u32) -> Depth {
    Depth::Commits(NonZeroU32::new(n).expect("not zero"))
}

fn deepen(n: u32) -> Depth {
    Depth::Deepen(NonZeroU32::new(n).expect("not zero"))
}

fn option(depth: Depth) -> String {
    match depth {
        Depth::Commits(n) => format!("--depth={n}"),
        Depth::Deepen(n) => format!("--deepen={n}"),
        _ => "--unshallow".into(),
    }
}

/// A server with `main` (`c1` to `c5`) and `topic` (`t1` and `t2` on `c3`), an annotated tag on
/// `c2` and one on `c5`.
struct Fixture {
    dir: tempfile::TempDir,
    server: Server,
    srv: Repo,
    format: Format,
    version: &'static str,
}

impl Fixture {
    fn new(format: Format, version: &'static str) -> Fixture {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let srv = Repo::init(&dir.path().join("root/srv.git"), format, true);
        for message in ["c1", "c2", "c3", "c4", "c5"] {
            srv.commit("refs/heads/main", message);
        }
        srv.git(&["branch", "topic", "main~2"]);
        srv.commit("refs/heads/topic", "t1");
        srv.commit("refs/heads/topic", "t2");
        srv.git(&["tag", "-a", "-m", "old", "old", "main~3"]);
        srv.git(&["tag", "-a", "-m", "tip", "tip", "main"]);
        Fixture {
            server: Server::start(&dir.path().join("root")),
            dir,
            srv,
            format,
            version,
        }
    }

    fn client(&self, name: &str) -> Repo {
        self.client_with(name, "fetch = +refs/heads/*:refs/remotes/origin/*\n")
    }

    /// A client with `remote` after the URL in its configuration.
    fn client_with(&self, name: &str, remote: &str) -> Repo {
        let client = Repo::init(&self.dir.path().join(name), self.format, false);
        client.configure(&format!(
            "[gc]\nauto = 0\n[protocol]\nversion = {}\n[remote \"origin\"]\nurl = {}\n{remote}",
            self.version,
            self.server.url("srv.git")
        ));
        client
    }

    /// Put the boundary of the server at `rev`.
    fn limit_server(&self, rev: &str) {
        let id = self.srv.id(rev);
        std::fs::write(self.srv.git_dir.join("shallow"), format!("{id}\n")).expect("write it");
    }
}

/// The commits at the boundary, sorted.
fn boundary(repo: &Repo) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(repo.git_dir.join("shallow")).ok()?;
    let mut ids: Vec<String> = text.lines().map(str::to_owned).collect();
    ids.sort();
    Some(ids)
}

/// The messages of the history of `rev`, from the newest on.
fn history(repo: &Repo, rev: &str) -> String {
    repo.git(&["log", "--format=%s", rev]).replace('\n', " ")
}

fn look(repo: &Repo) -> (Option<Vec<String>>, State) {
    (boundary(repo), repo.state())
}

/// Check that no file of a fetch is left, apart from packs.
fn assert_clean(repo: &Repo, what: &str) {
    assert!(repo.leftovers().is_empty(), "{what}");
    for entry in std::fs::read_dir(&repo.git_dir).expect("readable directory") {
        let name = entry.expect("readable entry").file_name();
        let name = name.to_string_lossy().into_owned();
        assert!(!name.starts_with(".tmp"), "{what}: {name}");
    }
}

/// The packs, and how many objects each has.
fn packs(repo: &Repo) -> BTreeMap<String, usize> {
    std::fs::read_dir(repo.git_dir.join("objects/pack"))
        .expect("readable directory")
        .map(|entry| entry.expect("readable entry").file_name())
        .filter_map(|name| name.into_string().ok())
        .filter(|name| name.ends_with(".idx"))
        .map(|name| {
            let path = format!(".git/objects/pack/{name}");
            let listed = repo.git(&["verify-pack", "-v", &path]);
            let is_object = |line: &&str| line.split(' ').next().is_some_and(|id| id.len() == 40);
            let count = listed.lines().filter(is_object).count();
            (name, count)
        })
        .collect()
}

fn run(repo: &Repo, depth: Option<Depth>) -> Result<Outcome, Error> {
    fetch(&repo.path, "origin", |prepare| with_depth(prepare, depth))
}

fn with_depth(prepare: Prepare<'_>, depth: Option<Depth>) -> Prepare<'_> {
    match depth {
        Some(depth) => prepare.depth(depth),
        None => prepare,
    }
}

fn adjust<'repo>(prepare: Prepare<'repo>, refspecs: &[&str], depth: Depth) -> Prepare<'repo> {
    prepare.refspecs(refspecs.iter().copied()).depth(depth)
}

/// Fetch with git in one repository and with gitperoxide in the other, and compare the results.
fn compare(git: &Repo, own: &Repo, depth: Option<Depth>, what: &str) {
    let what = format!("{what}: {depth:?}");
    let args: Vec<String> = depth.map(option).into_iter().collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (success, err) = git_fetch(&git.path, &args, "origin");
    let result = run(own, depth);
    assert_eq!(
        (result.as_ref().is_ok_and(Outcome::is_complete), look(own)),
        (success, look(git)),
        "{what}\n{err}\n{result:#?}"
    );
    assert_clean(own, &what);
    git::fsck(&own.path);
}

#[test]
fn history_is_limited_and_extended() {
    for (format, version) in [
        (Format::Sha1, "0"),
        (Format::Sha1, "1"),
        (Format::Sha256, "2"),
    ] {
        let f = Fixture::new(format, version);
        let (git, own) = (f.client("git"), f.client("own"));
        for depth in [
            Some(commits(1)),
            Some(commits(3)),
            Some(commits(1)),
            Some(deepen(1)),
            None,
            Some(Depth::Full),
            Some(commits(2)),
            Some(commits(50)),
            Some(deepen(1)),
        ] {
            compare(&git, &own, depth, &format!("{format:?} v{version}"));
        }
    }
}

#[test]
fn history_is_limited_while_the_remote_changes() {
    for version in VERSIONS {
        let f = Fixture::new(Format::Sha1, version);
        let (git, own) = (f.client("git"), f.client("own"));
        for (step, depth) in [
            Some(commits(2)),
            None,
            Some(commits(1)),
            Some(deepen(2)),
            None,
            Some(Depth::Full),
        ]
        .into_iter()
        .enumerate()
        {
            // git applies a depth only to the refs with new values, so both get one.
            f.srv.commit("refs/heads/main", &format!("m{step}"));
            f.srv.commit("refs/heads/topic", &format!("n{step}"));
            f.srv.git(&["tag", &format!("v{step}"), "main"]);
            compare(&git, &own, depth, &format!("v{version} step {step}"));
        }
    }
}

#[test]
fn histories_start_with_any_depth() {
    for version in ["0", "2"] {
        for (name, depth) in [
            ("one", commits(1)),
            ("all", commits(50)),
            ("most", commits(u32::MAX >> 1)),
            ("deepen", deepen(1)),
        ] {
            let f = Fixture::new(Format::Sha1, version);
            let (git, own) = (f.client("git"), f.client("own"));
            compare(&git, &own, Some(depth), &format!("v{version} {name}"));
        }
    }
}

/// A number that does not fit what git's remotes read is for everything. A shallow remote adds the
/// present depth to it.
#[test]
fn large_depths_are_for_everything() {
    for version in ["0", "2"] {
        for depth in [commits(u32::MAX), deepen(u32::MAX)] {
            let f = Fixture::new(Format::Sha1, version);
            let own = f.client("own");
            run(&own, Some(commits(1))).expect("fetched");
            run(&own, Some(depth)).expect("fetched");
            assert_eq!(boundary(&own), None, "v{version} {depth:?}");
            assert_eq!(history(&own, MAIN), "c5 c4 c3 c2 c1");
            git::fsck(&own.path);

            let f = Fixture::new(Format::Sha1, version);
            f.limit_server("main~2");
            let own = f.client("own");
            run(&own, Some(commits(1))).expect("fetched");
            run(&own, Some(depth)).expect("fetched");
            assert_eq!(history(&own, MAIN), "c5 c4 c3", "v{version} {depth:?}");
            git::fsck(&own.path);
        }
    }
}

#[test]
fn shallow_remotes_limit_the_history_too() {
    for version in VERSIONS {
        for (name, depth) in [("one", commits(1)), ("more", commits(9))] {
            let f = Fixture::new(Format::Sha1, version);
            f.limit_server("main~2");
            let (git, own) = (f.client("git"), f.client("own"));
            let what = format!("v{version} {name}");
            compare(&git, &own, Some(depth), &what);
            f.srv.commit("refs/heads/main", "c6");
            compare(&git, &own, None, &what);
            compare(&git, &own, Some(Depth::Full), &what);
        }
    }
}

/// The remote has to be told of many commits, which takes more than one request.
#[test]
fn many_local_commits_do_not_matter() {
    for (version, algorithm) in [
        ("0", "consecutive"),
        ("0", "skipping"),
        ("1", "noop"),
        ("2", "consecutive"),
        ("2", "skipping"),
    ] {
        let f = Fixture::new(Format::Sha1, version);
        let clients = ["git", "own"].map(|name| f.client(name));
        for client in &clients {
            client.git(&["config", "fetch.negotiationAlgorithm", algorithm]);
            client.git(&["fetch", "--quiet", "--depth=2", "origin"]);
            let input: String = (0..70)
                .map(|n| {
                    // Later commits follow the one before without being told to.
                    let from = match n {
                        0 => format!("from {MAIN}^0\n"),
                        _ => String::new(),
                    };
                    format!(
                        "commit refs/heads/local\ncommitter A <a@example.com> {} +0000\n\
                         data 1\nl\n{from}M 100644 inline l{n}\ndata 1\nx\n",
                        2_000_000_000 + n
                    )
                })
                .collect();
            git::run_with(
                &client.path,
                &["fast-import", "--quiet"],
                input.as_bytes(),
                &[],
            );
        }
        let [git, own] = &clients;
        for depth in [commits(1), commits(4)] {
            f.srv.commit("refs/heads/main", "next");
            f.srv.commit("refs/heads/topic", "next");
            let what = format!("v{version} {algorithm}");
            compare(git, own, Some(depth), &what);
        }
    }
}

/// The commit-graph has the parents of commits at the boundary.
#[test]
fn a_commit_graph_does_not_hide_the_boundary() {
    let f = Fixture::new(Format::Sha1, "2");
    let (git, own) = (f.client("git"), f.client("own"));
    compare(&git, &own, None, "complete");
    for client in [&git, &own] {
        client.git(&["commit-graph", "write", "--reachable"]);
    }
    for depth in [Some(commits(2)), None, Some(deepen(1)), Some(Depth::Full)] {
        f.srv.commit("refs/heads/main", "next");
        f.srv.commit("refs/heads/topic", "next");
        compare(&git, &own, depth, "with a commit-graph");
    }
}

#[test]
fn tags_need_not_lead_to_commits() {
    for version in ["0", "2"] {
        let f = Fixture::new(Format::Sha1, version);
        f.srv.git(&["tag", "tree", "main^{tree}"]);
        f.srv.git(&["tag", "-a", "-m", "blob", "blob", "main:c5"]);
        let remote = "fetch = +refs/heads/*:refs/remotes/origin/*\ntagOpt = --tags\n";
        let (git, own) = (f.client_with("git", remote), f.client_with("own", remote));
        for depth in [Some(commits(1)), Some(deepen(1)), None, Some(Depth::Full)] {
            compare(&git, &own, depth, &format!("v{version}"));
        }
    }
}

/// The value that the ref had is past the new boundary.
#[test]
fn shortened_updates_are_not_fast_forwards() {
    for version in ["0", "2"] {
        let f = Fixture::new(Format::Sha1, version);
        let remote = "fetch = refs/heads/*:refs/remotes/origin/*\n";
        let (git, own) = (f.client_with("git", remote), f.client_with("own", remote));
        compare(&git, &own, None, "complete");
        for name in ["refs/heads/main", "refs/heads/topic"] {
            f.srv.commit(name, "x1");
            f.srv.commit(name, "x2");
        }
        let before = git::refs(&own.path);
        compare(&git, &own, Some(commits(1)), "rejected");
        assert_eq!(git::refs(&own.path), before);
        assert!(boundary(&own).is_some());

        // git may still go by the old boundary, and only update them the next time.
        git_fetch(&git.path, &["--depth=4"], "origin");
        let (success, err) = git_fetch(&git.path, &["--depth=4"], "origin");
        assert!(success, "{err}");
        let outcome = run(&own, Some(commits(4))).expect("fetched");
        assert!(
            outcome.refs[..2]
                .iter()
                .all(|entry| matches!(entry.status, Status::FastForward)),
            "{outcome:#?}"
        );
        assert_eq!(boundary(&own), boundary(&git));
        assert_eq!(own.state().refs, git.state().refs);
    }
}

#[test]
fn refspecs_choose_what_is_limited() {
    for (version, cases) in [
        (
            "0",
            [
                (false, &["main"][..]),
                (true, &["refs/heads/*:refs/x/*"]),
                (true, &[]),
            ],
        ),
        (
            "2",
            [
                (false, &["main:refs/x/main", "+topic:refs/x/topic"]),
                (false, &["refs/tags/old:refs/tags/old"]),
                (true, &["main"]),
            ],
        ),
    ] {
        for (url, refspecs) in cases {
            let f = Fixture::new(Format::Sha1, version);
            let (git, own) = (f.client("git"), f.client("own"));
            let address = f.server.url("srv.git");
            // Only the depth is another one from the second on.
            for depth in [commits(1), commits(2), deepen(1), Depth::Full] {
                if depth == Depth::Full && boundary(&git).is_none() {
                    // git fails.
                    continue;
                }
                let what = format!("v{version} {url} {refspecs:?} {depth:?}");
                let option = option(depth);
                let mut args = vec!["fetch", &option];
                args.push(if url { &address } else { "origin" });
                args.extend(refspecs);
                let out = git::output(&git.path, &args);
                let result = if url {
                    fetch_url(&own.path, &address, |prepare| {
                        adjust(prepare, refspecs, depth)
                    })
                } else {
                    fetch(&own.path, "origin", |prepare| {
                        adjust(prepare, refspecs, depth)
                    })
                };
                assert_eq!(
                    (result.as_ref().is_ok_and(Outcome::is_complete), look(&own)),
                    (out.status.success(), look(&git)),
                    "{what}\n{}\n{result:#?}",
                    String::from_utf8_lossy(&out.stderr)
                );
                assert_clean(&own, &what);
            }
            git::fsck(&own.path);
        }
    }
}

/// git limits only the refs with new values, if there are any.
#[test]
fn a_depth_is_for_all_refs_that_are_fetched() {
    for version in ["0", "2"] {
        let f = Fixture::new(Format::Sha1, version);
        let own = f.client("own");
        run(&own, Some(commits(3))).expect("fetched");
        f.srv.commit("refs/heads/topic", "t3");
        let outcome = run(&own, Some(commits(2))).expect("fetched");
        assert!(outcome.is_complete());
        assert_eq!(history(&own, MAIN), "c5 c4", "v{version}");
        assert_eq!(history(&own, TOPIC), "t3 t2", "v{version}");
        git::fsck(&own.path);
    }
}

/// The remote would count from a new tag on an old commit, and shorten the history.
#[test]
fn tags_that_follow_do_not_count() {
    for version in ["0", "2"] {
        for annotated in [false, true] {
            let f = Fixture::new(Format::Sha1, version);
            let (git, own) = (f.client("git"), f.client("own"));
            for client in [&git, &own] {
                client.git(&["fetch", "--quiet", "--depth=4", "origin"]);
            }
            let tag: &[&str] = match annotated {
                true => &["tag", "-a", "-m", "new", "new", "main~3"],
                false => &["tag", "new", "main~3"],
            };
            f.srv.git(tag);
            let what = format!("v{version} {annotated}");
            // git counts from the tag, but leaves `main` alone as it has no new value.
            git_fetch(&git.path, &["--deepen=1"], "origin");
            run(&own, Some(deepen(1))).expect("fetched");
            for client in [&git, &own] {
                assert_eq!(history(client, MAIN), "c5 c4 c3 c2 c1", "{what}");
                assert_eq!(client.id("new"), f.srv.id("new"), "{what}");
            }

            // The tag stays complete when the history of `main` gets shorter.
            own.git(&["tag", "-d", "new"]);
            run(&own, Some(commits(1))).expect("fetched");
            assert_eq!(history(&own, MAIN), "c5", "{what}");
            assert_eq!(own.id("new"), f.srv.id("new"), "{what}");
            assert_eq!(history(&own, "new"), "c2 c1", "{what}");
            assert_clean(&own, &what);
            git::fsck(&own.path);
        }
    }
}

/// The remote counts from the ref with the shortest history. Of refs without new values, git
/// deepens all too.
#[test]
fn deepening_counts_from_the_shortest_history() {
    for version in ["0", "2"] {
        for changed in [false, true] {
            let what = format!("v{version} {changed}");
            let f = Fixture::new(Format::Sha1, version);
            // To git, a tag that follows is a ref with a new value too.
            let remote = "fetch = +refs/heads/*:refs/remotes/origin/*\ntagOpt = --no-tags\n";
            let (git, own) = (f.client_with("git", remote), f.client_with("own", remote));
            for client in [&git, &own] {
                client.git(&["fetch", "--quiet", "--depth=1", "origin"]);
                client.git(&["fetch", "--quiet", "--depth=4", "origin", "main"]);
                assert_eq!(history(client, MAIN), "c5 c4 c3 c2");
                assert_eq!(history(client, TOPIC), "t2");
            }
            if changed {
                f.srv.commit("refs/heads/topic", "t3");
                run(&own, Some(deepen(2))).expect("fetched");
                // That of `t3` has two commits before this, so the depth is four. It goes on to the
                // boundary of `main`, as they share `c3`.
                assert_eq!(history(&own, MAIN), "c5 c4 c3 c2", "{what}");
                assert_eq!(history(&own, TOPIC), "t3 t2 t1 c3 c2", "{what}");
            } else {
                compare(&git, &own, Some(deepen(1)), &what);
                assert_eq!(history(&own, MAIN), "c5 c4", "{what}");
            }
            git::fsck(&own.path);
        }
    }
}

/// As long as a commit is there without its history, such as after an interrupted fetch, the remote
/// would send all of that with a tag for it. git limits the history of the tag too.
#[test]
fn tags_that_follow_do_not_bring_what_a_depth_leaves_out() {
    for version in ["0", "2"] {
        for annotated in [false, true] {
            let what = format!("v{version} {annotated}");
            let f = Fixture::new(Format::Sha1, version);
            f.srv.git(&["tag", "-d", "old", "tip"]);
            let tag: &[&str] = match annotated {
                true => &["tag", "-a", "-m", "new", "new", "main"],
                false => &["tag", "new", "main"],
            };
            f.srv.git(tag);
            let remote = "fetch = +refs/heads/main:refs/remotes/origin/main\nprune = true\n\
                          fetch = +refs/old/*:refs/tags/*\n";
            let own = f.client_with("own", remote);
            own.git(&[
                "fetch",
                "--quiet",
                "--depth=1",
                "--no-tags",
                "origin",
                "main",
            ]);
            own.git(&["update-ref", "-d", MAIN]);
            std::fs::remove_file(own.git_dir.join("shallow")).expect("remove it");
            f.srv.commit("refs/heads/main", "c6");
            f.srv.commit("refs/heads/main", "c7");
            // A tag that is pruned and cannot be fetched again stays.
            let other = own.commit("refs/heads/other", "other");
            own.git(&["tag", "new", "other"]);

            for depth in [commits(1), deepen(1)] {
                let outcome = run(&own, Some(depth)).expect("fetched");
                assert!(outcome.is_complete(), "{what}");
                assert!(outcome.pruned.is_empty(), "{what}");
                assert_eq!(own.id("new"), other, "{what}");
                let parent = git::output(&own.path, &["cat-file", "-e", &f.srv.id("new~1")]);
                assert!(!parent.status.success(), "{what}");
            }
            own.git(&["tag", "-d", "new"]);
            run(&own, Some(Depth::Full)).expect("fetched");
            assert_eq!(own.id("new"), f.srv.id("new"), "{what}");
            assert_eq!(history(&own, "new"), "c5 c4 c3 c2 c1", "{what}");
            assert_clean(&own, &what);
            git::fsck(&own.path);
        }
    }
}

/// What is asked for is shorter than the depth, so no boundary is left.
#[test]
fn tags_that_follow_are_left_out_without_a_boundary_too() {
    for version in ["0", "2"] {
        let f = Fixture::new(Format::Sha1, version);
        let own = f.client_with("own", "fetch = +refs/heads/one:refs/remotes/origin/one\n");
        own.git(&[
            "fetch",
            "--quiet",
            "--depth=1",
            "--no-tags",
            "origin",
            "main",
        ]);
        std::fs::remove_file(own.git_dir.join("shallow")).expect("remove it");
        let one = f.srv.commit_on(None, "one");
        f.srv.git(&["update-ref", "refs/heads/one", &one]);

        run(&own, Some(commits(2))).expect("fetched");
        assert_eq!(boundary(&own), None, "v{version}");
        assert_eq!(own.id("refs/remotes/origin/one"), one, "v{version}");
        assert_eq!(own.git(&["tag"]), "", "v{version}");
        git::fsck(&own.path);

        run(&own, None).expect("fetched");
        assert_eq!(history(&own, "tip"), "c5 c4 c3 c2 c1", "v{version}");
    }
}

/// The remote does not send again what is past the boundary.
#[test]
fn tags_that_follow_use_what_is_past_the_boundary() {
    for version in ["0", "2"] {
        let f = Fixture::new(Format::Sha1, version);
        let own = f.client("own");
        run(&own, None).expect("fetched");
        run(&own, Some(commits(1))).expect("fetched");
        f.srv.git(&["tag", "-a", "-m", "new", "new", "main~1"]);
        f.srv.commit("refs/heads/main", "c6");
        let before = packs(&own);
        run(&own, Some(commits(1))).expect("fetched");
        assert_eq!(history(&own, "new"), "c4 c3 c2 c1", "v{version}");
        // That of the tag has nothing else.
        let new: Vec<usize> = packs(&own)
            .into_iter()
            .filter(|(name, _)| !before.contains_key(name))
            .map(|(_, count)| count)
            .collect();
        assert!(new.contains(&1), "v{version}: {new:?}");
        git::fsck(&own.path);
    }
}

/// git fails.
#[test]
fn everything_can_be_asked_for_in_a_complete_repository() {
    for version in ["0", "2"] {
        let f = Fixture::new(Format::Sha1, version);
        let own = f.client("own");
        for message in ["c6", "c7"] {
            assert!(run(&own, Some(Depth::Full)).expect("fetched").is_complete());
            assert_eq!(own.id(MAIN), f.srv.id("main"));
            assert_eq!(boundary(&own), None);
            f.srv.commit("refs/heads/main", message);
        }
        // This would make the repository shallow.
        f.limit_server("main");
        let refs = git::refs(&own.path);
        let err = run(&own, Some(Depth::Full)).expect_err("the remote is shallow");
        assert!(
            matches!(err, Error::Transport(_) | Error::Incomplete),
            "{err:?}"
        );
        assert_eq!(git::refs(&own.path), refs);
        assert_eq!(boundary(&own), None);
    }
}

/// Fetch, and check that it fails and leaves everything but `FETCH_HEAD` as it was.
fn assert_fails(own: &Repo, depth: Option<Depth>, what: &str) -> Error {
    let read = || std::fs::read(own.git_dir.join("shallow")).ok();
    let (refs, shallow) = (git::refs(&own.path), read());
    let err = run(own, depth).expect_err(what);
    assert_eq!(git::refs(&own.path), refs, "{what}");
    assert_eq!(read(), shallow, "{what}");
    err
}

/// The pkt-lines of a response that changes the boundary, and has the pack of `objects`.
fn response(srv: &Repo, boundary: &[String], objects: &[&str]) -> Vec<u8> {
    let mut body = b"0011shallow-info\n".to_vec();
    for line in boundary {
        body.extend_from_slice(format!("{:04x}{line}", line.len() + 4).as_bytes());
    }
    body.extend_from_slice(b"0001");
    body.extend_from_slice(&packfile(&pack(srv, objects)));
    body
}

/// All objects that `rev` leads to.
fn objects(srv: &Repo, rev: &str) -> String {
    srv.git(&["rev-list", "--objects", "--no-object-names", rev])
}

#[test]
fn incomplete_packs_do_not_change_the_boundary() {
    let f = Fixture::new(Format::Sha1, "2");
    let (main, topic) = (f.srv.id("main"), f.srv.id("topic"));
    let second = f.srv.id("main~1");

    let shallow = f.client("shallow");
    shallow.git(&["fetch", "--quiet", "--depth=1", "origin"]);

    // The commit without its tree, in a repository without a boundary.
    let own = f.client("empty");
    let lines = [format!("shallow {main}"), format!("shallow {topic}")];
    f.server
        .on_fetch(OnFetch::Body(response(&f.srv, &lines, &[&main, &topic])));
    let err = assert_fails(&own, Some(commits(1)), "no trees");
    assert!(matches!(err, Error::Incomplete), "{err:?}");
    assert_clean(&own, "no trees");

    // The history gets longer, without what is needed for that.
    let lines = [format!("unshallow {main}"), format!("shallow {second}")];
    // That a local ref leads to the tip does not mean that what is before it is complete.
    for (what, objects) in [
        ("no parent", &[main.as_str()][..]),
        ("no tree of the parent", &[&main, &second]),
    ] {
        f.server
            .on_fetch(OnFetch::Body(response(&f.srv, &lines, objects)));
        let err = assert_fails(&shallow, Some(commits(2)), what);
        assert!(matches!(err, Error::Incomplete), "{what}: {err:?}");
        assert_clean(&shallow, what);
    }
}

/// The remote says that the history of a ref that is not fetched goes on, but does not send it.
/// git takes that.
#[test]
fn histories_of_other_refs_stay_complete() {
    let f = Fixture::new(Format::Sha1, "2");
    let own = f.client("own");
    own.git(&["fetch", "--quiet", "--depth=1", "origin"]);
    own.git(&[
        "config",
        "remote.origin.fetch",
        "+refs/heads/main:refs/remotes/origin/main",
    ]);
    let lines = ["main", "topic"].map(|name| format!("unshallow {}", f.srv.id(name)));
    let all = objects(&f.srv, "main");
    let all: Vec<&str> = all.lines().collect();
    f.server
        .on_fetch(OnFetch::Body(response(&f.srv, &lines, &all)));
    let err = assert_fails(&own, Some(Depth::Full), "the history of topic is missing");
    assert!(matches!(err, Error::Incomplete), "{err:?}");
    assert_clean(&own, "topic");
    git::fsck(&own.path);

    // With what topic needs, the same is fine. The tag follows now that its commit is there.
    let both = f.srv.git(&[
        "rev-list",
        "--objects",
        "--no-object-names",
        "main",
        "topic",
        "old",
    ]);
    let both: Vec<&str> = both.lines().collect();
    f.server
        .on_fetch(OnFetch::Body(response(&f.srv, &lines, &both)));
    run(&own, Some(Depth::Full)).expect("fetched");
    assert_eq!(boundary(&own), None);
    git::fsck(&own.path);
}

#[test]
fn a_locked_boundary_is_not_changed() {
    let f = Fixture::new(Format::Sha1, "2");
    let own = f.client("own");
    let lock = own.git_dir.join("shallow.lock");
    std::fs::write(&lock, "").expect("write it");
    let asked = || {
        let requests = f.server.requests();
        requests.iter().filter(|r| r.method == "POST").count()
    };
    let before = asked();
    let err = assert_fails(&own, Some(commits(1)), "it is locked");
    assert!(matches!(err, Error::Shallow(_)), "{err:?}");
    // For the refs, but not for objects.
    assert_eq!(asked(), before + 1);
    assert!(lock.exists());
    // Nothing is to be changed without a depth.
    run(&own, None).expect("fetched");
    std::fs::remove_file(lock).expect("remove it");
    run(&own, Some(commits(1))).expect("fetched");
}

#[test]
fn remotes_need_to_support_depths() {
    for version in VERSIONS {
        let f = Fixture::new(Format::Sha1, version);
        let own = f.client("own");
        run(&own, Some(commits(1))).expect("fetched");

        // Protocol v2 has no capability of its own for this.
        if version != "2" {
            f.server.hide_capabilities(&["deepen-relative"]);
            let err = assert_fails(&own, Some(deepen(1)), "it is not offered");
            assert!(matches!(err, Error::Unsupported(_)), "{err:?}");
            run(&own, Some(commits(2))).expect("fetched");
        }

        f.server.hide_capabilities(&["shallow"]);
        for depth in [commits(1), deepen(1), Depth::Full] {
            let err = assert_fails(&own, Some(depth), "it is not offered");
            assert!(matches!(err, Error::Unsupported(_)), "{err:?}");
        }
        // Nothing is asked for that needs it.
        for (name, depth) in [("full", Depth::Full), ("deepen", deepen(1))] {
            let complete = f.client(name);
            for _ in 0..2 {
                run(&complete, Some(depth)).expect("fetched");
                assert_eq!(boundary(&complete), None);
                assert_eq!(history(&complete, MAIN), "c5 c4 c3 c2 c1");
            }
        }
    }
}

/// git could not read the boundary, or not use the repository.
#[test]
fn only_commits_can_be_at_the_boundary() {
    for (format, other) in [
        (Format::Sha1, "1".repeat(64)),
        (Format::Sha256, "1".repeat(40)),
    ] {
        let f = Fixture::new(format, "2");
        let (main, topic) = (f.srv.id("main"), f.srv.id("topic"));
        let blob = f.srv.id("main:dir/file");
        let ids = ["main", "topic"].map(|name| objects(&f.srv, name));
        let ids: Vec<&str> = ids.iter().flat_map(|ids| ids.lines()).collect();
        // No tags, which the packs here do not have.
        let remote = "fetch = +refs/heads/*:refs/remotes/origin/*\ntagOpt = --no-tags\n";
        let own = f.client_with("own", remote);
        // Of an id that is too long, git reads as much as it needs.
        let wrong = match format {
            Format::Sha1 => vec![&blob],
            Format::Sha256 => vec![&other, &blob],
        };
        for wrong in wrong {
            let lines = [&main, &topic, wrong].map(|id| format!("shallow {id}"));
            f.server
                .on_fetch(OnFetch::Body(response(&f.srv, &lines, &ids)));
            let err = assert_fails(&own, Some(commits(1)), wrong);
            assert!(
                matches!(err, Error::Protocol(_) | Error::Transport(_)),
                "{err:?}"
            );
            assert_clean(&own, wrong);
        }
        // One that is not there does no harm.
        let unknown: String = other.chars().cycle().take(main.len()).collect();
        let long = format!("{unknown}1");
        for id in [&unknown, &long] {
            let lines = [&main, &topic, id].map(|id| format!("shallow {id}"));
            f.server
                .on_fetch(OnFetch::Body(response(&f.srv, &lines, &ids)));
            run(&own, Some(commits(1))).expect("fetched");
            assert!(boundary(&own).expect("shallow").contains(&unknown));
            git::fsck(&own.path);
        }
    }
}

/// What is left past the boundary may be incomplete.
#[test]
fn trees_past_the_boundary_are_not_taken_as_there() {
    let f = Fixture::new(Format::Sha1, "2");
    let before = f.srv.id("main");
    let trees = f.srv.git(&[
        "ls-tree",
        "-r",
        "-t",
        "--format=%(objecttype) %(objectname)",
        "main",
    ]);
    let mut without_blobs = vec![f.srv.id("main^{tree}")];
    without_blobs.extend(
        trees
            .lines()
            .filter_map(|line| line.strip_prefix("tree "))
            .map(str::to_owned),
    );
    let tip = git::commit_tree(&f.srv.path, &without_blobs[0], &[&before], "same tree");
    f.srv.git(&["update-ref", "refs/heads/main", &tip]);

    let remote = "fetch = +refs/heads/main:refs/remotes/origin/main\ntagOpt = --no-tags\n";
    let own = f.client_with("own", remote);
    let with = |commit| {
        let mut ids: Vec<&str> = without_blobs.iter().map(String::as_str).collect();
        ids.push(commit);
        ids
    };
    let past = pack(&f.srv, &with(&before));
    git::run_with(&own.path, &["unpack-objects", "-q"], &past, &[]);
    let lines = [format!("shallow {tip}")];
    f.server
        .on_fetch(OnFetch::Body(response(&f.srv, &lines, &with(&tip))));
    let err = assert_fails(&own, Some(commits(1)), "no blobs");
    assert!(matches!(err, Error::Incomplete), "{err:?}");
}

#[test]
fn nothing_to_fetch_changes_no_boundary() {
    let f = Fixture::new(Format::Sha1, "2");
    let own = f.client_with("own", "fetch = +refs/heads/none/*:refs/remotes/origin/*\n");
    let outcome = run(&own, Some(commits(1))).expect("fetched");
    assert!(outcome.refs.is_empty());
    assert_eq!(boundary(&own), None);
}

#[test]
fn worktrees_share_the_boundary() {
    let f = Fixture::new(Format::Sha1, "2");
    let clients = ["git", "own"].map(|name| {
        let client = f.client(name);
        client.git(&["fetch", "--quiet", "--depth=1", "origin"]);
        let linked = f.dir.path().join(format!("{name}-linked"));
        let path = linked.to_str().expect("UTF-8");
        client.git(&["worktree", "add", "--quiet", "--detach", path, MAIN]);
        (client, linked)
    });
    let [(git, git_linked), (own, own_linked)] = &clients;
    for depth in [commits(3), deepen(1)] {
        let (success, err) = git_fetch(git_linked, &[&option(depth)], "origin");
        assert!(success, "{err}");
        fetch(own_linked, "origin", |prepare| prepare.depth(depth)).expect("fetched");
        assert_eq!(boundary(own), boundary(git));
        assert!(boundary(own).is_some());
        assert_eq!(own.state().refs, git.state().refs);
        let git_dir = own.git_dir.join("worktrees/own-linked");
        assert!(git_dir.is_dir() && !git_dir.join("shallow").exists());
        assert_clean(own, "linked");
    }
}

#[test]
fn interrupts_keep_the_boundary() {
    gitperoxide_testsuite::tls::install_crypto_provider();
    let f = Fixture::new(Format::Sha1, "2");
    let own = f.client("own");
    run(&own, Some(commits(1))).expect("fetched");
    let before = look(&own);
    let interrupt = Arc::new(AtomicBool::new(false));
    let set = Arc::clone(&interrupt);
    f.server.on_fetch(OnFetch::Call(Box::new(move || {
        set.store(true, Ordering::Relaxed);
    })));
    let repo = open(&own.path);
    let err = gitperoxide::fetch::prepare(&repo, "origin".into())
        .depth(commits(3))
        .execute(&mut gix::progress::Discard, &interrupt)
        .expect_err("it was interrupted");
    assert!(matches!(err, Error::Interrupted), "{err:?}");
    let after = look(&own);
    assert_eq!((after.0, after.1.refs), (before.0, before.1.refs));
    assert_clean(&own, "interrupted");
}

/// One repository is used for all fetches, and the time of the file never changes.
#[test]
fn an_open_repository_sees_the_boundary_change() {
    gitperoxide_testsuite::tls::install_crypto_provider();
    let f = Fixture::new(Format::Sha1, "2");
    let own = f.client("own");
    run(&own, Some(commits(2))).expect("fetched");
    let path = own.git_dir.join("shallow");
    let time = std::fs::metadata(&path)
        .and_then(|data| data.modified())
        .expect("it is shallow");
    let repo = open(&own.path);
    assert!(repo.shallow_commits().expect("readable").is_some());
    for (step, depth) in [Some(commits(4)), None, Some(commits(2)), None]
        .into_iter()
        .enumerate()
    {
        let tip = f.srv.commit("refs/heads/main", &format!("m{step}"));
        let tag = format!("v{step}");
        f.srv.git(&["tag", &tag, "main"]);
        let prepare = gitperoxide::fetch::prepare(&repo, "origin".into());
        let outcome = with_depth(prepare, depth)
            .execute(&mut gix::progress::Discard, &AtomicBool::new(false))
            .expect("fetched");
        let main = &outcome.refs[0];
        assert!(
            matches!(main.status, Status::FastForward),
            "{step}: {outcome:#?}"
        );
        assert_eq!(own.id(MAIN), tip);
        assert_eq!(own.id(&format!("refs/tags/{tag}")), tip);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_modified(time))
            .expect("set the time");
    }
    git::fsck(&own.path);
}

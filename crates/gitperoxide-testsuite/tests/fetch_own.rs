//! Scenarios of fetches where gitperoxide does something else than git on purpose, or that check
//! its own errors.

use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use gitperoxide::fetch::{Error, Outcome, Rejection, Status};
use gitperoxide::{checkout, gix, push};
use gitperoxide_testsuite::driver::{
    Mode, Remote, checkout_with_gitperoxide, open, push_with_gitperoxide,
};
use gitperoxide_testsuite::fetch::{Repo, fetch, git_fetch, pack};
use gitperoxide_testsuite::git::{self, Format};
use gitperoxide_testsuite::server::{OnFetch, Redirect, Server};

const MAIN: &str = "refs/remotes/origin/main";

/// A server with `main` and `topic`, and a client that fetched from it.
struct Fixture {
    dir: tempfile::TempDir,
    server: Server,
    srv: Repo,
    client: Repo,
}

impl Fixture {
    fn new(format: Format) -> Fixture {
        Fixture::with(
            format,
            false,
            "fetch = +refs/heads/*:refs/remotes/origin/*\n",
        )
    }

    fn with(format: Format, bare: bool, remote: &str) -> Fixture {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let srv = Repo::init(&dir.path().join("root/srv.git"), format, true);
        srv.commit("refs/heads/main", "c1");
        srv.git(&["branch", "topic", "main"]);
        srv.commit("refs/heads/main", "c2");
        let server = Server::start(&dir.path().join("root"));
        let client = Repo::init(&dir.path().join("client"), format, bare);
        client.configure(&format!(
            "[remote \"origin\"]\nurl = {}\n{remote}",
            server.url("srv.git")
        ));
        client.git(&["fetch", "--quiet", "origin"]);
        Fixture {
            dir,
            server,
            srv,
            client,
        }
    }

    fn fetch(&self) -> Result<Outcome, Error> {
        let result = fetch(&self.client.path, "origin", |prepare| prepare);
        assert!(self.client.leftovers().is_empty(), "{result:?}");
        result
    }

    fn fetch_head(&self) -> String {
        std::fs::read_to_string(self.client.git_dir.join("FETCH_HEAD")).expect("FETCH_HEAD")
    }

    /// The refs of the client, which must not change if a fetch fails.
    fn refs(&self) -> String {
        git::refs(&self.client.path)
    }

    /// Fetch, and check that it fails before anything is sent or changed.
    fn assert_refused(&self, what: &str) -> Error {
        let (before, requests) = (self.client.state(), self.server.requests().len());
        let err = self.fetch().expect_err(what);
        assert_eq!(self.client.state(), before, "{what}");
        assert_eq!(self.server.requests().len(), requests, "{what}");
        err
    }
}

fn status<'a>(outcome: &'a Outcome, remote_ref: &str) -> &'a Status {
    &outcome
        .refs
        .iter()
        .find(|entry| entry.remote_ref == remote_ref)
        .unwrap_or_else(|| panic!("{remote_ref} in {outcome:#?}"))
        .status
}

#[test]
fn outcomes_tell_what_was_fetched() {
    for format in Format::ALL {
        let f = Fixture::new(format);
        let old = f.srv.id("main");
        let new = f.srv.commit("refs/heads/main", "c3");
        f.srv.git(&["tag", "v1", "main"]);
        let outcome = f.fetch().expect("fetched");
        assert!(outcome.is_complete());
        assert_eq!(outcome.url, f.server.url("srv.git"));
        assert_eq!(outcome.remote_head, Some("refs/heads/main".into()));
        assert!(matches!(
            status(&outcome, "refs/heads/main"),
            Status::FastForward
        ));
        assert!(matches!(
            status(&outcome, "refs/heads/topic"),
            Status::UpToDate
        ));
        assert!(matches!(status(&outcome, "refs/tags/v1"), Status::New));
        let main = &outcome.refs[0];
        assert_eq!(
            main.local_ref.as_ref().map(|name| name.to_string()),
            Some(MAIN.into())
        );
        assert_eq!(main.old.map(|id| id.to_string()), Some(old));
        assert_eq!(main.new.to_string(), new);
    }
}

/// Write the refs of the server as packed refs only, where names may differ only in case.
fn pack_refs(srv: &Repo, names: &[(&str, &str)]) {
    let mut names = names.to_vec();
    names.sort_unstable();
    let lines: String = names
        .iter()
        .map(|(name, id)| format!("{id} {name}\n"))
        .collect();
    std::fs::remove_dir_all(srv.git_dir.join("refs/heads")).expect("remove loose refs");
    std::fs::create_dir(srv.git_dir.join("refs/heads")).expect("create directory");
    std::fs::write(
        srv.git_dir.join("packed-refs"),
        format!("# pack-refs with: sorted \n{lines}"),
    )
    .expect("write packed refs");
}

#[test]
fn refs_that_differ_only_in_case_do_not_overwrite_each_other() {
    for format in Format::ALL {
        let f = Fixture::new(format);
        f.client.git(&["config", "core.ignoreCase", "true"]);
        let (main, topic) = (f.srv.id("main"), f.srv.id("topic"));
        let names = [
            ("refs/heads/main", main.as_str()),
            ("refs/heads/MAIN", topic.as_str()),
            ("refs/heads/Topic/x", topic.as_str()),
            ("refs/heads/topic", topic.as_str()),
            ("refs/heads/Two", main.as_str()),
            ("refs/heads/two", topic.as_str()),
        ];
        pack_refs(&f.srv, &names);
        for _ in 0..2 {
            let outcome = f.fetch().expect("fetched");
            assert!(!outcome.is_complete());
            for (name, conflicts) in [
                ("refs/heads/main", false),
                ("refs/heads/MAIN", true),
                ("refs/heads/topic", false),
                ("refs/heads/Topic/x", true),
                ("refs/heads/Two", false),
                ("refs/heads/two", true),
            ] {
                let status = status(&outcome, name);
                assert_eq!(
                    matches!(status, Status::Rejected(Rejection::CaseConflict)),
                    conflicts,
                    "{name}: {status:?}"
                );
            }
            assert_eq!(f.client.id(MAIN), main);
            assert_eq!(f.client.id("refs/remotes/origin/Two"), main);
        }
    }
}

#[test]
fn refs_are_found_below_directories_spelled_in_another_case() {
    for format in Format::ALL {
        let f = Fixture::new(format);
        f.client.git(&["config", "core.ignoreCase", "true"]);
        let main = f.srv.id("main");
        f.client
            .git(&["update-ref", "refs/remotes/origin/Feature/a", MAIN]);
        f.srv.git(&["branch", "feature/b", "main"]);
        let fetched = |expected: fn(&Status) -> bool, prune: bool| {
            let outcome =
                fetch(&f.client.path, "origin", |prepare| prepare.prune(prune)).expect("fetched");
            assert!(outcome.is_complete(), "{outcome:#?}");
            let status = status(&outcome, "refs/heads/feature/b");
            assert!(expected(status), "{status:?}");
            assert_eq!(f.client.id("refs/remotes/origin/feature/b"), main);
        };
        fetched(|status| matches!(status, Status::New), false);
        fetched(|status| matches!(status, Status::UpToDate), false);
        fetched(|status| matches!(status, Status::UpToDate), true);
    }
}

#[test]
fn refs_that_change_during_the_fetch_are_not_overwritten() {
    for format in Format::ALL {
        let f = Fixture::new(format);
        f.srv.commit("refs/heads/main", "c3");
        f.srv.git(&["branch", "fresh", "main"]);
        let (path, mine) = (f.client.path.clone(), f.client.id("origin/topic"));
        let value = mine.clone();
        f.server.on_fetch(OnFetch::Call(Box::new(move || {
            for name in [MAIN, "refs/remotes/origin/fresh"] {
                git::run(&path, &["update-ref", name, &value]);
            }
        })));
        let outcome = f.fetch().expect("the fetch itself succeeds");
        assert!(!outcome.is_complete());
        for name in ["main", "fresh"] {
            let status = status(&outcome, &format!("refs/heads/{name}"));
            assert!(matches!(status, Status::Failed(err) if matches!(**err, Error::Ref(_))));
            assert_eq!(f.client.id(&format!("origin/{name}")), mine);
        }
    }
}

#[test]
fn branches_checked_out_during_the_fetch_are_not_changed() {
    for format in Format::ALL {
        let f = Fixture::with(
            format,
            false,
            "fetch = +refs/heads/topic:refs/heads/topic\n",
        );
        f.client
            .git(&["checkout", "--quiet", "-b", "work", "topic"]);
        let before = f.client.id("topic");
        f.srv.commit("refs/heads/topic", "t2");
        let path = f.client.path.clone();
        f.server.on_fetch(OnFetch::Call(Box::new(move || {
            git::run(&path, &["checkout", "--quiet", "topic"]);
        })));
        let outcome = f.fetch().expect("the fetch itself succeeds");
        let status = status(&outcome, "refs/heads/topic");
        assert!(
            matches!(status, Status::Failed(err) if matches!(**err, Error::CheckedOut(_))),
            "{status:?}"
        );
        assert_eq!(f.client.id("topic"), before);
        assert_eq!(f.client.git(&["status", "--porcelain"]).trim(), "");
    }
}

#[test]
fn checked_out_branches_are_not_pruned_and_the_others_are() {
    for format in Format::ALL {
        let f = Fixture::new(format);
        f.client.git(&[
            "checkout",
            "--quiet",
            "--no-track",
            "-b",
            "work",
            "origin/main",
        ]);
        f.client.git(&["branch", "--no-track", "main", "work"]);
        let refspec = "+refs/heads/*:refs/heads/*";
        f.client
            .git(&["config", "--replace-all", "remote.origin.fetch", refspec]);
        f.client.git(&["config", "remote.origin.prune", "true"]);
        for name in ["old1", "old2", "old3"] {
            f.client.git(&["branch", name, "main"]);
        }
        f.client.git(&["pack-refs", "--all"]);
        f.client.git(&["branch", "loose", "main"]);
        // One that cannot be deleted does not keep the others.
        let lock = f.client.git_dir.join("refs/heads/old2.lock");
        std::fs::write(&lock, "").expect("write lock file");
        let outcome = fetch(&f.client.path, "origin", |prepare| prepare).expect("fetched");
        std::fs::remove_file(&lock).expect("remove lock file");
        let pruned: Vec<_> = outcome
            .pruned
            .iter()
            .map(|entry| (entry.name.to_string(), entry.error.is_none()))
            .collect();
        assert_eq!(
            pruned,
            [
                ("refs/heads/loose".to_owned(), true),
                ("refs/heads/old1".into(), true),
                ("refs/heads/old2".into(), false),
                ("refs/heads/old3".into(), true),
                ("refs/heads/work".into(), false),
            ]
        );
        for (name, _) in pruned.iter().filter(|(_, gone)| *gone) {
            assert_eq!(git::rev_parse(&f.client.path, name), None, "{name}");
            assert!(!f.client.git_dir.join("logs").join(name).exists());
        }
        for (name, _) in pruned.iter().filter(|(_, gone)| !gone) {
            assert_eq!(f.client.id(name), f.srv.id("main"), "{name}");
        }
    }
}

#[test]
fn refs_that_change_during_the_fetch_are_not_pruned() {
    for format in Format::ALL {
        let f = Fixture::new(format);
        f.client.git(&["config", "remote.origin.prune", "true"]);
        f.client.git(&["branch", "old", "origin/topic"]);
        f.client
            .git(&["update-ref", "refs/remotes/origin/gone", MAIN]);
        f.srv.git(&["branch", "-D", "topic"]);
        f.srv.commit("refs/heads/main", "c3");
        let (path, mine) = (f.client.path.clone(), f.client.id(MAIN));
        let value = mine.clone();
        f.server.on_fetch(OnFetch::Call(Box::new(move || {
            git::run(&path, &["update-ref", "refs/remotes/origin/topic", &value]);
        })));
        let outcome = f.fetch().expect("the fetch itself succeeds");
        let pruned: Vec<_> = outcome
            .pruned
            .iter()
            .map(|entry| (entry.name.to_string(), entry.error.is_none()))
            .collect();
        assert_eq!(
            pruned,
            [
                ("refs/remotes/origin/gone".to_owned(), true),
                ("refs/remotes/origin/topic".into(), false),
            ]
        );
        assert_eq!(f.client.id("refs/remotes/origin/topic"), mine);
    }
}

#[test]
fn locked_packed_refs_are_waited_for_once() {
    let f = Fixture::new(Format::Sha1);
    f.client.git(&["config", "remote.origin.prune", "true"]);
    f.client.git(&["config", "core.packedRefsTimeout", "1000"]);
    for n in 0..30 {
        let name = format!("refs/remotes/origin/old{n}");
        f.client.git(&["update-ref", &name, MAIN]);
    }
    f.client.git(&["pack-refs", "--all"]);
    let lock = f.client.git_dir.join("packed-refs.lock");
    std::fs::write(&lock, "").expect("write lock file");
    let start = Instant::now();
    let outcome = fetch(&f.client.path, "origin", |prepare| prepare).expect("fetched");
    let elapsed = start.elapsed();
    std::fs::remove_file(&lock).expect("remove lock file");
    assert_eq!(outcome.pruned.len(), 30);
    assert!(outcome.pruned.iter().all(|entry| entry.error.is_some()));
    assert!(f.refs().contains("origin/old29"));
    assert!(elapsed < Duration::from_secs(15), "{elapsed:?}");
}

#[test]
fn linked_worktrees_have_their_own_fetch_head() {
    for format in Format::ALL {
        let f = Fixture::new(format);
        let other = f.dir.path().join("other");
        let shown = git::shell_path(&other);
        f.client.git(&[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            &shown,
            "origin/main",
        ]);
        let tip = f.srv.commit("refs/heads/main", "c3");
        let before = f.fetch_head();
        let outcome = fetch(&other, "origin", |prepare| prepare).expect("fetched");
        assert!(outcome.is_complete());
        assert_eq!(f.client.id(MAIN), tip);
        assert_eq!(f.fetch_head(), before);
        assert_eq!(git::rev_parse(&other, "FETCH_HEAD"), Some(tip));
    }
}

#[test]
fn what_leads_to_no_commit_is_not_for_merge() {
    for format in Format::ALL {
        let f = Fixture::new(format);
        f.srv
            .git(&["tag", "-a", "-m", "tree", "tree", "main^{tree}"]);
        let refspec = "refs/tags/tree:refs/tags/tree";
        f.client
            .git(&["config", "--replace-all", "remote.origin.fetch", refspec]);
        let outcome = f.fetch().expect("fetched");
        let merged: Vec<_> = outcome.refs.iter().map(|entry| entry.for_merge).collect();
        assert_eq!(merged, [false]);
        assert!(f.fetch_head().contains("\tnot-for-merge\t"));
    }
}

/// git asks for them too if another object is missing, which remotes refuse over v0 and v1.
#[test]
fn ids_in_refspecs_are_not_asked_for_if_they_are_there() {
    for format in Format::ALL {
        for version in ["2", "1", "0"] {
            let f = Fixture::new(format);
            f.client.git(&["config", "protocol.version", version]);
            let id = f.client.id("origin/main~1");
            let refspec = format!("{id}:refs/x/old");
            f.client
                .git(&["config", "--add", "remote.origin.fetch", &refspec]);
            let tip = f.srv.commit("refs/heads/main", "c3");
            assert!(f.fetch().expect("fetched").is_complete());
            assert_eq!(f.client.id("refs/x/old"), id);
            assert_eq!(f.client.id(MAIN), tip);
        }
    }
}

#[test]
fn the_branch_of_head_is_not_pruned_from_a_bare_repository() {
    for format in Format::ALL {
        let f = Fixture::with(
            format,
            true,
            "fetch = +refs/*:refs/*\nprune = true\nmirror = true\n",
        );
        let head = f.client.id("refs/heads/main");
        f.srv.git(&["symbolic-ref", "HEAD", "refs/heads/topic"]);
        f.srv.git(&["update-ref", "-d", "refs/heads/main"]);
        f.srv.git(&["branch", "extra", "topic"]);
        f.client.git(&["update-ref", "refs/heads/old", "topic"]);
        let outcome = f.fetch().expect("fetched");
        assert!(!outcome.is_complete());
        let pruned: Vec<_> = outcome
            .pruned
            .iter()
            .map(|entry| (entry.name.to_string(), entry.error.is_none()))
            .collect();
        assert_eq!(
            pruned,
            [
                ("refs/heads/main".into(), false),
                ("refs/heads/old".into(), true)
            ]
        );
        assert_eq!(f.client.id("refs/heads/main"), head);
        // git makes HEAD of such a repository follow the remote's.
        assert_eq!(f.client.state().head, "ref: refs/heads/main\n");
    }
}

#[test]
fn tags_that_match_negative_refspecs_are_not_fetched() {
    for format in Format::ALL {
        let f = Fixture::new(format);
        f.client
            .git(&["config", "--add", "remote.origin.fetch", "^refs/tags/x*"]);
        f.srv.commit("refs/heads/main", "c3");
        f.srv.commit("refs/heads/main", "c4");
        f.srv.git(&["tag", "x1", "main~1"]);
        f.srv.git(&["tag", "v1", "main~1"]);
        let outcome = f.fetch().expect("fetched");
        assert!(outcome.is_complete());
        assert!(git::rev_parse(&f.client.path, "refs/tags/v1").is_some());
        assert_eq!(git::rev_parse(&f.client.path, "refs/tags/x1"), None);
    }
}

#[test]
fn branches_in_use_are_found_whatever_names_them() {
    for format in Format::ALL {
        let remote = "fetch = +refs/heads/topic:refs/heads/alias\n";
        let f = Fixture::with(format, false, remote);
        f.client.git(&["update-ref", "-d", "refs/heads/alias"]);
        f.client
            .git(&["symbolic-ref", "refs/heads/alias", "refs/heads/main"]);
        let err = f.fetch().expect_err("main is checked out");
        assert!(matches!(err, Error::CheckedOut(name) if name == "refs/heads/main"));

        // A rebase with `--update-refs` sets these when it ends.
        f.client.git(&["symbolic-ref", "-d", "refs/heads/alias"]);
        let null = "0".repeat(f.srv.id("main").len());
        let dir = f.client.git_dir.join("rebase-merge");
        std::fs::create_dir(&dir).expect("create directory");
        std::fs::write(
            dir.join("update-refs"),
            format!("refs/heads/a\n{null}\n{null}\nrefs/heads/alias\n{null}\n{null}\n"),
        )
        .expect("write update-refs");
        assert!(matches!(f.fetch(), Err(Error::CheckedOut(name)) if name == "refs/heads/alias"));
    }
}

#[test]
fn incomplete_packs_change_no_refs() {
    for format in Format::ALL {
        let f = Fixture::new(format);
        f.client.git(&["config", "remote.origin.prune", "true"]);
        f.srv.git(&["branch", "-D", "topic"]);
        let parent = f.srv.commit("refs/heads/main", "c3");
        let tip = f.srv.commit("refs/heads/main", "c4");
        let id = |rev: &str| f.srv.id(rev);
        let refs = f.refs();
        let all = [
            tip.clone(),
            parent.clone(),
            id("main^{tree}"),
            id("main:dir"),
            id("main:dir/file"),
            id("main~1^{tree}"),
            id("main~1:dir"),
            id("main~1:dir/file"),
        ];
        for missing in 1..all.len() {
            let objects: Vec<&str> = all
                .iter()
                .enumerate()
                .filter(|(index, _)| *index != missing)
                .map(|(_, id)| id.as_str())
                .collect();
            // Each round starts without the objects of those before it.
            let f = {
                let other = Fixture::new(format);
                other.client.git(&["config", "remote.origin.prune", "true"]);
                other.srv.git(&["branch", "-D", "topic"]);
                other.srv.commit("refs/heads/main", "c3");
                other.srv.commit("refs/heads/main", "c4");
                other
            };
            f.server.on_fetch(OnFetch::Pack(pack(&f.srv, &objects)));
            let err = f.fetch().expect_err("an object is missing");
            assert!(matches!(err, Error::Incomplete), "{missing}: {err:?}");
            assert_eq!(f.refs(), refs);
            assert_eq!(f.fetch_head(), "");
        }
        // A pack that is not one at all.
        f.server.on_fetch(OnFetch::Pack(b"PACK nonsense".to_vec()));
        let err = f.fetch().expect_err("no pack");
        assert!(matches!(err, Error::Pack(_)), "{err:?}");
        assert_eq!(f.refs(), refs);
    }
}

#[test]
fn objects_that_are_there_without_what_they_lead_to_are_fetched() {
    for format in Format::ALL {
        // The commit came here without the rest, as after an interrupted copy.
        let f = Fixture::new(format);
        f.srv.commit("refs/heads/main", "c3");
        let tip = f.srv.commit("refs/heads/main", "c4");
        let commit = pack(&f.srv, &[&tip]);
        git::run_with(&f.client.path, &["unpack-objects", "-q"], &commit, &[]);
        assert!(f.fetch().expect("fetched").is_complete());
        assert_eq!(f.client.id(MAIN), tip);
        git::fsck(&f.client.path);

        // A tree of another branch is missing, which this fetch has nothing to do with.
        let f = Fixture::new(format);
        f.client.commit("refs/heads/broken", "b1");
        let tree = f.client.id("broken^{tree}");
        f.client.remove_object(&tree);
        let tip = f.srv.commit("refs/heads/main", "c3");
        assert!(f.fetch().expect("fetched").is_complete());
        assert_eq!(f.client.id(MAIN), tip);

        // The history of another branch is broken.
        let f = Fixture::new(format);
        let parent = f.client.commit("refs/heads/broken", "b1");
        f.client.commit("refs/heads/broken", "b2");
        f.client.remove_object(&parent);
        let tip = f.srv.commit("refs/heads/main", "c3");
        assert!(f.fetch().expect("fetched").is_complete());
        assert_eq!(f.client.id(MAIN), tip);
    }
}

#[test]
fn tags_follow_if_the_remote_cannot_include_them() {
    for format in Format::ALL {
        for version in ["1", "2"] {
            let f = Fixture::new(format);
            f.client.git(&["config", "protocol.version", version]);
            if version == "1" {
                f.server.hide_capabilities(&["include-tag", "symref"]);
            } else {
                f.server.on_fetch(OnFetch::WithoutIncludeTag);
            }
            // Tags of branch tips are asked for along with the branches, others are not.
            f.srv.commit("refs/heads/main", "c3");
            f.srv.commit("refs/heads/main", "c4");
            f.srv.git(&["tag", "-a", "-m", "v1", "v1", "main~1"]);
            let posts = f.server.requests().len();
            let outcome = f.fetch().expect("fetched");
            assert!(outcome.is_complete(), "{outcome:#?}");
            // With v1 the remote did not tell, but only `main` has the value of HEAD.
            assert_eq!(outcome.remote_head, Some("refs/heads/main".into()));
            assert_eq!(f.client.id("refs/tags/v1"), f.srv.id("refs/tags/v1"));
            // The list of refs comes with a POST in v2, and each pack with one at least.
            let posts = f.server.requests().len() - posts - 1;
            assert!(posts >= if version == "1" { 2 } else { 3 }, "{posts}");
        }
    }
}

#[test]
fn tags_whose_own_request_fails_leave_the_rest() {
    for format in Format::ALL {
        let f = Fixture::new(format);
        f.client.git(&["config", "protocol.version", "1"]);
        f.server.hide_capabilities(&["include-tag"]);
        let tip = {
            f.srv.commit("refs/heads/main", "c3");
            f.srv.commit("refs/heads/main", "c4")
        };
        f.srv.git(&["tag", "-a", "-m", "v1", "v1", "main~1"]);
        let (srv, tag) = (f.srv.git_dir.clone(), f.srv.id("refs/tags/v1"));
        let mut requests = 0;
        f.server.on_fetch(OnFetch::Call(Box::new(move || {
            requests += 1;
            if requests == 2 {
                let path = srv.join("objects").join(&tag[..2]).join(&tag[2..]);
                std::fs::remove_file(path).expect("remove the tag object");
            }
        })));
        let outcome = f.fetch().expect("the branches are fetched");
        assert!(!outcome.is_complete());
        assert!(matches!(
            status(&outcome, "refs/tags/v1"),
            Status::Failed(_)
        ));
        assert_eq!(f.client.id(MAIN), tip);
        assert_eq!(git::rev_parse(&f.client.path, "refs/tags/v1"), None);
        assert!(!f.fetch_head().contains("v1"));
    }
}

#[test]
fn tags_that_cannot_be_fetched_again_are_not_pruned() {
    for format in Format::ALL {
        let f = Fixture::with(
            format,
            false,
            "fetch = refs/heads/*:refs/tags/*\nprune = true\n",
        );
        f.client.git(&["tag", "v1", "main"]);
        f.srv.git(&["tag", "-a", "-m", "v1", "v1", "topic"]);
        let (srv, tag) = (f.srv.git_dir.clone(), f.srv.id("refs/tags/v1"));
        f.server.on_fetch(OnFetch::Call(Box::new(move || {
            let path = srv.join("objects").join(&tag[..2]).join(&tag[2..]);
            std::fs::remove_file(path).ok();
        })));
        let before = f.client.id("refs/tags/v1");
        let outcome = f.fetch().expect("the branches are fetched");
        assert!(
            matches!(status(&outcome, "refs/tags/v1"), Status::Failed(_)),
            "{outcome:#?}"
        );
        assert!(outcome.pruned.is_empty(), "{outcome:#?}");
        assert_eq!(f.client.id("refs/tags/v1"), before);
        let tag = outcome.refs.iter().find(|r| r.remote_ref == "refs/tags/v1");
        let old = tag.and_then(|tag| tag.old).map(|id| id.to_string());
        assert_eq!(old, Some(before));
    }
}

#[test]
fn a_shallow_remote_does_not_make_the_repository_shallow() {
    for format in Format::ALL {
        let f = Fixture::new(format);
        let tip = f.srv.commit_on(Some(&f.srv.id("topic")), "s1");
        let tip = f.srv.commit_on(Some(&tip), "s2");
        f.srv.git(&["update-ref", "refs/heads/shallow", &tip]);
        std::fs::write(f.srv.git_dir.join("shallow"), format!("{tip}\n")).expect("write it");
        let refs = f.refs();
        let err = f.fetch().expect_err("the remote is shallow");
        assert!(
            matches!(err, Error::Transport(_) | Error::Incomplete),
            "{err:?}"
        );
        assert_eq!(f.refs(), refs);
        assert!(!f.client.git_dir.join("shallow").exists());
    }
}

#[test]
fn shallow_repositories_can_fetch() {
    for format in Format::ALL {
        let f = Fixture::new(format);
        let client = Repo::init(&f.dir.path().join("shallow"), format, false);
        client.configure(&format!(
            "[remote \"origin\"]\nurl = {}\nfetch = +refs/heads/*:refs/remotes/origin/*\n",
            f.server.url("srv.git")
        ));
        client.git(&["fetch", "--quiet", "--depth=1", "origin"]);
        let shallow = std::fs::read(client.git_dir.join("shallow")).expect("it is shallow");
        let tip = f.srv.commit("refs/heads/main", "c3");
        let outcome = fetch(&client.path, "origin", |prepare| prepare).expect("fetched");
        assert!(outcome.is_complete());
        assert_eq!(client.id(MAIN), tip);
        assert_eq!(
            std::fs::read(client.git_dir.join("shallow")).ok(),
            Some(shallow)
        );
        git::fsck(&client.path);
    }
}

/// A client of `f` with protocol `version`, which git made shallow with `args`.
fn shallow_client(f: &Fixture, name: &str, format: Format, version: &str, args: &[&str]) -> Repo {
    let client = Repo::init(&f.dir.path().join(name), format, false);
    client.configure(&format!(
        "[protocol]\nversion = {version}\n[remote \"origin\"]\nurl = {}\n\
         fetch = +refs/heads/*:refs/remotes/origin/*\n",
        f.server.url("srv.git")
    ));
    let mut all = vec!["fetch", "--quiet"];
    all.extend(args);
    all.push("origin");
    client.git(&all);
    client
}

/// The remote is not told of commits past the boundary, as what they lead to may be missing.
#[test]
fn commits_past_the_boundary_are_not_taken_as_there() {
    for (format, version) in [(Format::Sha1, "2"), (Format::Sha256, "0")] {
        let f = Fixture::new(format);
        for message in ["c3", "c4", "c5"] {
            f.srv.commit("refs/heads/main", message);
        }
        let third = f.srv.id("main~2");
        // `c4` is at the boundary, and stays as the parent of a local commit that takes its place.
        let client = shallow_client(&f, "past", format, version, &["--depth=2"]);
        let local = client.commit_on(Some(&f.srv.id("main~1")), "local");
        client.git(&["update-ref", "refs/heads/local", &local]);
        for name in ["main", "topic"] {
            client.git(&["update-ref", "-d", &format!("refs/remotes/origin/{name}")]);
        }
        client.git(&["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"]);
        std::fs::write(client.git_dir.join("shallow"), format!("{local}\n")).expect("write it");

        // Nothing that is fetched is there already, or everything would be asked for.
        f.srv.commit("refs/heads/main", "c6");
        f.srv.git(&["update-ref", "refs/heads/side", &third]);
        f.srv.commit("refs/heads/side", "s1");
        let outcome = fetch(&client.path, "origin", |prepare| prepare).expect("fetched");
        assert!(outcome.is_complete(), "{outcome:#?}");
        git::fsck(&client.path);
    }
}

/// gix reads the boundary again only if the time of its file is later.
#[test]
fn the_boundary_is_read_again_whatever_its_time() {
    gitperoxide_testsuite::tls::install_crypto_provider();
    let f = Fixture::new(Format::Sha1);
    for message in ["c3", "c4", "c5", "c6"] {
        f.srv.commit("refs/heads/main", message);
    }
    let client = shallow_client(&f, "time", Format::Sha1, "2", &["--depth=1"]);
    let shallow = client.git_dir.join("shallow");
    let time = std::fs::metadata(&shallow)
        .and_then(|data| data.modified())
        .expect("it is shallow");
    let repo = open(&client.path);
    assert!(repo.shallow_commits().expect("readable").is_some());

    // With the old boundary, the value set here is not in the history of the new one.
    client.git(&["fetch", "--quiet", "--depth=4", "origin"]);
    client.git(&["update-ref", MAIN, &f.srv.id("main~2")]);
    std::fs::File::options()
        .write(true)
        .open(&shallow)
        .and_then(|file| file.set_modified(time))
        .expect("set the time");
    let outcome = gitperoxide::fetch::prepare(&repo, "origin".into())
        .execute(&mut gix::progress::Discard, &AtomicBool::new(false))
        .expect("fetched");
    assert!(
        matches!(status(&outcome, "refs/heads/main"), Status::FastForward),
        "{outcome:#?}"
    );
}

/// The remote is shallow, and the client more so. Before protocol v2, the remote tells its boundary
/// whatever is fetched.
#[test]
fn shallow_repositories_can_fetch_from_shallow_remotes() {
    for version in ["0", "1", "2"] {
        let f = Fixture::new(Format::Sha1);
        f.srv.git(&["update-ref", "-d", "refs/heads/topic"]);
        for message in ["c3", "c4", "c5"] {
            f.srv.commit("refs/heads/main", message);
        }
        let end = f.srv.id("main~2");
        std::fs::write(f.srv.git_dir.join("shallow"), format!("{end}\n")).expect("write it");
        let client = shallow_client(&f, "shallow", Format::Sha1, version, &["--depth=1"]);
        let shallow = || std::fs::read(client.git_dir.join("shallow")).expect("it is shallow");
        let before = shallow();

        let tip = f.srv.commit("refs/heads/main", "c6");
        let outcome = fetch(&client.path, "origin", |prepare| prepare).expect("fetched");
        assert!(outcome.is_complete(), "v{version}: {outcome:#?}");
        assert_eq!(client.id(MAIN), tip);
        assert_eq!(shallow(), before, "v{version}");
        git::fsck(&client.path);

        // This leads to the boundary of the remote, which the client does not have.
        f.srv.git(&["update-ref", "refs/heads/side", &end]);
        f.srv.commit("refs/heads/side", "s1");
        let refs = git::refs(&client.path);
        let err =
            fetch(&client.path, "origin", |prepare| prepare).expect_err("parents are missing");
        assert!(
            matches!(err, Error::Transport(_) | Error::Incomplete),
            "v{version}: {err:?}"
        );
        assert_eq!(git::refs(&client.path), refs, "v{version}");
        assert_eq!(shallow(), before, "v{version}");
        assert!(client.leftovers().is_empty(), "v{version}");
    }
}

#[test]
fn a_remote_that_never_sends_a_pack_is_an_error() {
    for version in ["0", "1"] {
        let f = Fixture::new(Format::Sha1);
        f.client.git(&["config", "protocol.version", version]);
        f.srv.commit("refs/heads/main", "c3");
        f.server.on_fetch(OnFetch::Body(b"0008NAK\n".to_vec()));
        let refs = f.refs();
        let err = f.fetch().expect_err("there is no pack");
        assert!(matches!(err, Error::Protocol(_)), "v{version}: {err:?}");
        assert_eq!(f.refs(), refs);
    }
}

#[test]
fn failures_to_connect_leave_fetch_head_empty() {
    let f = Fixture::new(Format::Sha1);
    let refs = f.refs();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a port");
    let port = listener.local_addr().expect("local address").port();
    drop(listener);
    let dead = format!("http://127.0.0.1:{port}/srv.git");
    for url in [dead, f.server.url("gone.git")] {
        f.client.git(&["config", "remote.origin.url", &url]);
        assert_ne!(f.fetch_head(), "");
        let err = f.fetch().expect_err("there is no repository");
        assert!(matches!(err, Error::Handshake(_)), "{err:?}");
        assert!(!format!("{err}").contains("127.0.0.1"));
        assert_eq!(f.fetch_head(), "");
        assert_eq!(f.refs(), refs);
        std::fs::write(f.client.git_dir.join("FETCH_HEAD"), "x").expect("write it");
    }
}

/// `err` and its sources, as a log may show them.
fn everything_shown(err: &dyn std::error::Error) -> String {
    let mut shown = format!("{err} {err:?}");
    let mut source = err.source();
    while let Some(err) = source {
        shown.push_str(&format!(" {err} {err:?}"));
        source = err.source();
    }
    shown
}

#[test]
fn errors_do_not_show_secrets_in_urls() {
    let f = Fixture::new(Format::Sha1);
    let redirect = |to: String| Redirect {
        status: 302,
        to,
        exact: true,
        methods: Vec::new(),
    };
    let authority = format!("user:SECRET@127.0.0.1:{}", f.server.port());
    f.server.redirect(
        "moved.git",
        redirect(format!("http://{authority}/other?sig=SECRET")),
    );
    for url in [
        "http://127.0.0.1:1/srv.git?token=SECRET".to_owned(),
        f.server.url("gone.git?token=SECRET"),
        f.server.url("moved.git"),
    ] {
        f.client.git(&["config", "remote.origin.url", &url]);
        let shown = everything_shown(&f.fetch().expect_err("it fails"));
        assert!(!shown.contains("SECRET"), "{shown}");

        let update = push::Update {
            local: Some(gix::ObjectId::from_hex(f.client.id(MAIN).as_bytes()).expect("an id")),
            remote_ref: "refs/heads/new".try_into().expect("a ref name"),
            expect: push::Expect::FastForward,
        };
        let remote = Remote::Named("origin".into());
        let failure =
            push_with_gitperoxide(&f.client.path, &remote, vec![update]).expect_err("it fails");
        let shown = everything_shown(&failure);
        assert!(
            shown.contains("could not push to http://127.0.0.1"),
            "{shown}"
        );
        assert!(!shown.contains("SECRET"), "{shown}");
    }
}

/// gix opens such repositories, but reads no refs from them.
#[test]
fn reftable_repositories_are_refused() {
    let f = Fixture::new(Format::Sha1);
    f.client
        .git(&["checkout", "--quiet", "-b", "work", "origin/main"]);
    f.client.git(&["refs", "migrate", "--ref-format=reftable"]);
    assert!(matches!(f.assert_refused("fetch"), Error::Unsupported(_)));

    let id = f.srv.id("main~1");
    let result = checkout_with_gitperoxide(&f.client.path, &id, Mode::Safe, false);
    assert!(
        matches!(result, Err(checkout::Error::Unsupported(_))),
        "{result:?}"
    );

    let commit = gix::ObjectId::from_hex(id.as_bytes()).expect("an id");
    let result = checkout::detach(&open(&f.client.path), commit, checkout::Mode::Safe)
        .execute(&mut gix::progress::Discard, &AtomicBool::new(false));
    assert!(
        matches!(result, Err(checkout::Error::Unsupported(_))),
        "{result:?}"
    );

    let update = push::Update {
        local: Some(commit),
        remote_ref: "refs/heads/new".try_into().expect("a ref name"),
        expect: push::Expect::FastForward,
    };
    let requests = f.server.requests().len();
    let remote = Remote::Named("origin".into());
    let failure =
        push_with_gitperoxide(&f.client.path, &remote, vec![update]).expect_err("refused");
    assert!(format!("{failure:?}").contains("refStorage"), "{failure:?}");
    assert_eq!(f.server.requests().len(), requests);
}

#[test]
fn other_object_formats_are_refused() {
    let f = Fixture::new(Format::Sha1);
    git::init(&f.dir.path().join("root/other.git"), Format::Sha256, true);
    f.client
        .git(&["config", "remote.origin.url", &f.server.url("other.git")]);
    assert!(matches!(f.fetch(), Err(Error::ObjectFormatMismatch { .. })));
}

#[test]
fn unsupported_settings_are_refused_before_connecting() {
    for text in [
        "[fetch]\nfsckObjects = true\n",
        "[transfer]\nfsckObjects\n",
        "[extensions]\npartialClone = origin\n",
        "[remote \"other\"]\nurl = x\npromisor = true\n",
        "[remote \"origin\"]\nserverOption = x\n",
        "[remote \"origin\"]\nvcs = x\n",
        "[remotes]\norigin = origin\n",
        "[core]\nsharedRepository = group\n",
        "[fetch]\nnegotiationAlgorithm = other\n",
        "[protocol]\nversion = 3\n",
        "[fetch]\nprune = maybe\n",
        "[fetch]\nfollowRemoteHEAD\n",
        "[remote \"origin\"]\nfetch = not a refspec\n",
        "[protocol \"http\"]\nallow = never\n",
        "[url \"ssh://h/\"]\ninsteadOf = http://\n",
        "[url \"http://user:pass@h/\"]\ninsteadOf = http://\n",
        "[hook \"x\"]\nevent = reference-transaction\ncommand = true\n",
    ] {
        let f = Fixture::new(Format::Sha1);
        f.client.configure(text);
        let err = f.assert_refused(text);
        assert!(matches!(err, Error::Unsupported(_)), "{text}: {err:?}");
        assert!(!err.to_string().contains("pass@"), "{err}");
    }
    // The refspec of `pruneTags` counts as one of the remote.
    let f = Fixture::new(Format::Sha1);
    f.client
        .git(&["config", "--unset-all", "remote.origin.fetch"]);
    f.client.configure(
        "[remote \"origin\"]\nprune = true\npruneTags = true\n[fetch]\nfollowRemoteHEAD\n",
    );
    let out = git::output(&f.client.path, &["fetch", "--quiet", "origin"]);
    assert!(!out.status.success(), "git succeeded");
    let err = f.assert_refused("fetch.followRemoteHEAD with pruneTags alone");
    assert!(matches!(err, Error::Unsupported(_)), "{err:?}");

    let f = Fixture::new(Format::Sha1);
    let of = |name: &str| fetch(&f.client.path, name, |prepare| prepare).expect_err("refused");
    assert!(matches!(of("gone"), Error::RemoteNotFound));
    f.client.configure("[remote \"empty\"]\nprune = true\n");
    assert!(matches!(of("empty"), Error::NoUrl));
}

#[test]
fn hooks_are_not_run() {
    let f = Fixture::new(Format::Sha1);
    f.srv.commit("refs/heads/main", "c3");
    let ran = f.dir.path().join("ran");
    let hook = f.client.git_dir.join("hooks/reference-transaction");
    std::fs::create_dir_all(hook.parent().expect("a parent")).expect("create directory");
    std::fs::write(
        &hook,
        format!("#!/bin/sh\necho ran >> '{}'\n", git::shell_path(&ran)),
    )
    .expect("write hook");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |mode| std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&hook, mode(0o644)).expect("make it a plain file");
        assert!(f.fetch().expect("git ignores the file").is_complete());
        std::fs::set_permissions(&hook, mode(0o755)).expect("make it executable");
    }
    assert!(matches!(f.assert_refused("hook"), Error::Unsupported(_)));
    let tip = f.srv.commit("refs/heads/main", "c4");
    let outcome = fetch(&f.client.path, "origin", |prepare| prepare.skip_hooks(true));
    assert!(outcome.expect("fetched").is_complete());
    assert_eq!(f.client.id(MAIN), tip);
    assert!(!ran.exists());
}

#[test]
fn committers_are_needed_only_for_reflogs() {
    let f = Fixture::new(Format::Sha1);
    f.srv.commit("refs/heads/main", "c3");
    f.client.git(&["config", "--unset", "user.name"]);
    f.client.git(&["config", "--unset", "user.email"]);
    assert!(f.fetch().expect("they are made up").is_complete());
    let log = std::fs::read_to_string(f.client.git_dir.join("logs").join(MAIN)).expect("reflog");
    let last = log.lines().last().expect("a line");
    assert!(
        last.contains('@') && last.ends_with("\tfetch: fast-forward"),
        "{last}"
    );

    // An empty name cannot be used.
    f.client.git(&["config", "user.name", ""]);
    f.srv.commit("refs/heads/main", "c4");
    let refs = f.refs();
    let requests = f.server.requests().len();
    assert!(matches!(f.fetch(), Err(Error::Unsupported(_))));
    assert_eq!(f.refs(), refs);
    // The connection and the list of refs, but no pack.
    assert_eq!(f.server.requests().len(), requests + 2);

    // Without reflogs it does not matter.
    f.client.git(&["config", "core.logAllRefUpdates", "false"]);
    std::fs::remove_dir_all(f.client.git_dir.join("logs")).expect("remove reflogs");
    assert!(f.fetch().expect("fetched").is_complete());
}

#[test]
fn interrupted_fetches_change_nothing() {
    let f = Fixture::new(Format::Sha1);
    f.srv.commit("refs/heads/main", "c3");
    let before = f.client.state();
    let repo = open(&f.client.path);
    let result = gitperoxide::fetch::prepare(&repo, "origin".into())
        .execute(&mut gix::progress::Discard, &AtomicBool::new(true));
    assert!(matches!(result, Err(Error::Interrupted)));
    assert_eq!(f.client.state(), before);
}

#[test]
fn remotes_that_stop_answering_time_out() {
    let f = Fixture::new(Format::Sha1);
    f.srv.commit("refs/heads/main", "c3");
    f.server.on_fetch(OnFetch::Stall);
    let timed = |timeout: Option<Duration>| {
        let start = Instant::now();
        let result = fetch(&f.client.path, "origin", |prepare| {
            prepare.with_http_client(Box::new(move |builder| {
                Ok(match timeout {
                    Some(timeout) => builder.timeout(timeout),
                    None => builder,
                })
            }))
        });
        assert!(matches!(result, Err(Error::Transport(_))), "{result:?}");
        start.elapsed()
    };
    assert!(timed(Some(Duration::from_secs(1))) < Duration::from_secs(20));
    let default = timed(None);
    assert!(
        (Duration::from_secs(25)..Duration::from_secs(50)).contains(&default),
        "{default:?}"
    );
    assert!(f.client.leftovers().is_empty());
}

#[test]
fn remotes_that_answer_slowly_do_not_time_out() {
    let f = Fixture::new(Format::Sha1);
    let tip = f.srv.commit("refs/heads/main", "c3");
    f.server
        .on_fetch(OnFetch::Slowly(6, Duration::from_secs(1)));
    let outcome = fetch(&f.client.path, "origin", |prepare| {
        prepare.with_http_client(Box::new(|builder| {
            Ok(builder.timeout(Duration::from_secs(3)))
        }))
    });
    assert!(outcome.expect("fetched").is_complete());
    assert_eq!(f.client.id(MAIN), tip);
}

#[test]
fn git_can_go_on_from_what_was_fetched() {
    for format in Format::ALL {
        let f = Fixture::new(format);
        f.client.git(&["checkout", "--quiet", "main"]);
        let tip = f.srv.commit("refs/heads/main", "c3");
        f.fetch().expect("fetched");
        f.client
            .git(&["merge", "--quiet", "--ff-only", "FETCH_HEAD"]);
        assert_eq!(f.client.id("HEAD"), tip);
        let (success, stderr) = git_fetch(&f.client.path, &[], "origin");
        assert!(success, "{stderr}");
    }
}

/// gix adds empty headers after a redirect to another server if the client is configured.
#[test]
fn redirects_to_another_server_get_no_other_headers() {
    let names = |configure: bool| {
        let f = Fixture::new(Format::Sha1);
        let other = Server::start(&f.dir.path().join("root"));
        f.server.redirect(
            "srv.git",
            Redirect {
                status: 302,
                to: other.url("srv.git"),
                exact: false,
                methods: Vec::new(),
            },
        );
        f.srv.commit("refs/heads/main", "c3");
        fetch(&f.client.path, "origin", |prepare| {
            if configure {
                prepare.with_http_client(Box::new(Ok))
            } else {
                prepare
            }
        })
        .expect("fetched");
        let mut empty: Vec<String> = other
            .requests()
            .into_iter()
            .flat_map(|request| request.headers)
            .filter(|(_, value)| value.is_empty())
            .map(|(name, _)| name.to_lowercase())
            .collect();
        empty.sort();
        empty.dedup();
        empty
    };
    assert_eq!(names(false), Vec::<String>::new());
    assert!(names(true).contains(&"authorization".to_owned()));
}

/// git reports a pack index that it cannot read, and goes on without that pack.
#[test]
fn pack_indices_that_cannot_be_read_do_not_stop_a_fetch() {
    for by_git in [true, false] {
        let f = Fixture::new(Format::Sha1);
        let name = format!("objects/pack/pack-{}", "1".repeat(40));
        for extension in ["pack", "idx"] {
            let file = f.client.git_dir.join(format!("{name}.{extension}"));
            std::fs::write(file, "broken").expect("write a file");
        }
        let new = f.srv.commit("refs/heads/main", "c3");
        f.srv.git(&["tag", "v1", "main"]);
        if by_git {
            assert!(git_fetch(&f.client.path, &[], "origin").0);
        } else {
            f.fetch().expect("fetched");
        }
        assert_eq!(f.client.id(MAIN), new);
        assert_eq!(f.client.id("v1"), new);
    }
}

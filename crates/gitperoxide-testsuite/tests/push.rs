//! Push scenarios: each runs with the git CLI and with gitperoxide from the same initial state,
//! and the resulting state of both repositories is compared.

use std::path::{Path, PathBuf};

use gitperoxide::gix;
use gitperoxide::push;
use gitperoxide_testsuite::driver::{
    Driver, GitCli, Gitperoxide, PushResult, Rejection, Remote, push_with_gitperoxide,
};
use gitperoxide_testsuite::git::{self, Format};
use gitperoxide_testsuite::server::Server;

const MAIN: &str = "refs/heads/main";
const TRACKING: &str = "refs/remotes/origin/main";

/// A client repository with a remote `origin` served over HTTP.
///
/// The server's `main` is at `c1`, which the client has fetched; the client's `main` is at `c2`,
/// a child of `c1` that the server does not have.
struct Fixture {
    _dir: tempfile::TempDir,
    server: Server,
    client: PathBuf,
    srv: PathBuf,
    c1: String,
    c2: String,
}

impl Fixture {
    fn new(format: Format) -> Fixture {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let client = dir.path().join("client");
        let root = dir.path().join("root");
        let srv = root.join("srv.git");
        git::init(&client, format, false);
        git::init(&srv, format, true);
        let c1 = git::commit(&client, "a", "a\n", "c1");
        git::run(&client, &["push", "--quiet", path(&srv), "main"]);

        let server = Server::start(&root);
        git::run(
            &client,
            &["remote", "add", "origin", &server.url("srv.git")],
        );
        git::run(&client, &["fetch", "--quiet", "origin"]);
        let c2 = git::commit(&client, "b", "b\n", "c2");
        Fixture {
            _dir: dir,
            server,
            client,
            srv,
            c1,
            c2,
        }
    }

    /// Set a ref of the server directly, as a push from elsewhere would.
    fn push_from_client_directly(&self, refspec: &str) {
        git::run(
            &self.client,
            &["push", "--quiet", "--force", path(&self.srv), refspec],
        );
    }

    /// What the scenarios compare between implementations.
    fn state(&self) -> State {
        git::fsck(&self.srv);
        State {
            server_refs: git::refs(&self.srv),
            client_remote_refs: git::run(
                &self.client,
                &[
                    "for-each-ref",
                    "--format=%(objectname) %(refname)",
                    "refs/remotes/",
                ],
            ),
            tracking: git::rev_parse(&self.client, TRACKING),
            tracking_reflog: git::last_reflog_message(&self.client, TRACKING),
        }
    }

    fn named(&self) -> Remote {
        Remote::Named("origin".into())
    }

    fn url(&self) -> Remote {
        Remote::Url(self.server.url("srv.git"))
    }
}

#[derive(Debug, PartialEq, Eq)]
struct State {
    server_refs: String,
    client_remote_refs: String,
    tracking: Option<String>,
    tracking_reflog: Option<String>,
}

fn path(p: &Path) -> &str {
    p.to_str().expect("temporary paths are UTF-8")
}

/// Run `scenario` with both drivers from fresh fixtures of `format` and return both results.
///
/// `setup` prepares the fixture and returns what to push; both drivers must see the same object
/// ids, which the fixed identity and dates guarantee.
fn compare(
    format: Format,
    setup: impl Fn(&Fixture) -> (Remote, String),
) -> [(PushResult, State); 2] {
    compare_ref(format, MAIN, setup)
}

/// Like [`compare`], pushing to `remote_ref`.
fn compare_ref(
    format: Format,
    remote_ref: &str,
    setup: impl Fn(&Fixture) -> (Remote, String),
) -> [(PushResult, State); 2] {
    let drivers: [&dyn Driver; 2] = [&GitCli, &Gitperoxide];
    let results = drivers.map(|driver| {
        let fixture = Fixture::new(format);
        let (remote, local) = setup(&fixture);
        let result = driver.push_fast_forward(&fixture.client, &remote, &local, remote_ref);
        (result, fixture.state())
    });
    assert_eq!(
        results[0],
        results[1],
        "{format:?}: {} and {} disagree",
        drivers[0].name(),
        drivers[1].name()
    );
    results
}

#[test]
fn fast_forward_to_named_remote() {
    for format in Format::ALL {
        let [(result, state), _] = compare(format, |f| (f.named(), f.c2.clone()));
        assert_eq!(result, PushResult::Ok, "{format:?}");
        let fixture = Fixture::new(format);
        assert!(
            state
                .server_refs
                .contains(&format!("{} {MAIN}", fixture.c2))
        );
        assert_eq!(state.tracking.as_deref(), Some(fixture.c2.as_str()));
        assert_eq!(state.tracking_reflog.as_deref(), Some("update by push"));
    }
}

#[test]
fn fast_forward_to_url_leaves_tracking_ref_alone() {
    for format in Format::ALL {
        let [(result, state), _] = compare(format, |f| (f.url(), f.c2.clone()));
        assert_eq!(result, PushResult::Ok, "{format:?}");
        let fixture = Fixture::new(format);
        assert!(
            state
                .server_refs
                .contains(&format!("{} {MAIN}", fixture.c2))
        );
        assert_eq!(state.tracking.as_deref(), Some(fixture.c1.as_str()));
    }
}

#[test]
fn fast_forward_without_objects_to_send() {
    for format in Format::ALL {
        let [(result, state), _] = compare(format, |f| {
            f.push_from_client_directly(&format!("{}:refs/heads/other", f.c2));
            (f.named(), f.c2.clone())
        });
        assert_eq!(result, PushResult::Ok, "{format:?}");
        let fixture = Fixture::new(format);
        assert!(
            state
                .server_refs
                .contains(&format!("{} {MAIN}", fixture.c2))
        );
    }
}

#[test]
fn non_fast_forward_is_rejected_before_sending() {
    for format in Format::ALL {
        let [(result, state), _] = compare(format, |f| {
            git::run(&f.client, &["checkout", "--quiet", "-b", "side", &f.c1]);
            let side = git::commit(&f.client, "c", "c\n", "side");
            git::run(&f.client, &["checkout", "--quiet", "main"]);
            f.push_from_client_directly(&format!("{side}:{MAIN}"));
            git::run(&f.client, &["fetch", "--quiet", "origin"]);
            (f.named(), f.c2.clone())
        });
        assert_eq!(
            result,
            PushResult::Rejected(Rejection::NonFastForward),
            "{format:?}"
        );
        assert!(!state.server_refs.contains(&Fixture::new(format).c2));
    }
}

#[test]
fn unknown_remote_tip_is_rejected_as_fetch_first() {
    for format in Format::ALL {
        let [(result, state), _] = compare(format, |f| {
            let other = f.client.parent().expect("has parent").join("other");
            git::run(
                f.client.parent().expect("has parent"),
                &["clone", "--quiet", path(&f.srv), path(&other)],
            );
            git::commit(&other, "d", "d\n", "elsewhere");
            git::run(&other, &["push", "--quiet", "origin", "main"]);
            (f.named(), f.c2.clone())
        });
        assert_eq!(
            result,
            PushResult::Rejected(Rejection::FetchFirst),
            "{format:?}"
        );
        let fixture = Fixture::new(format);
        assert!(!state.server_refs.contains(&fixture.c2));
        assert_eq!(state.tracking.as_deref(), Some(fixture.c1.as_str()));
    }
}

#[test]
fn existing_tag_is_rejected_even_for_a_fast_forward() {
    for format in Format::ALL {
        let [(result, state), _] = compare_ref(format, "refs/tags/t", |f| {
            f.push_from_client_directly(&format!("{}:refs/tags/t", f.c1));
            (f.named(), f.c2.clone())
        });
        assert_eq!(
            result,
            PushResult::Rejected(Rejection::AlreadyExists),
            "{format:?}"
        );
        let fixture = Fixture::new(format);
        assert!(
            state
                .server_refs
                .contains(&format!("{} refs/tags/t", fixture.c1))
        );
    }
}

#[test]
fn only_the_first_matching_fetch_refspec_is_updated() {
    for format in Format::ALL {
        let [(result, state), _] = compare(format, |f| {
            git::run(
                &f.client,
                &[
                    "config",
                    "--add",
                    "remote.origin.fetch",
                    "+refs/heads/main:refs/remotes/mirror/main",
                ],
            );
            (f.named(), f.c2.clone())
        });
        assert_eq!(result, PushResult::Ok, "{format:?}");
        assert!(!state.client_remote_refs.contains("refs/remotes/mirror/"));
    }
}

#[test]
fn tracking_ref_is_updated_without_a_configured_identity() {
    for format in Format::ALL {
        let [(result, state), _] = compare(format, |f| {
            git::run(&f.client, &["config", "--unset", "user.name"]);
            git::run(&f.client, &["config", "--unset", "user.email"]);
            (f.named(), f.c2.clone())
        });
        assert_eq!(result, PushResult::Ok, "{format:?}");
        assert_eq!(state.tracking_reflog.as_deref(), Some("update by push"));
    }
}

/// Replacements apply to the fast-forward check but not to the objects sent, as in git.
#[test]
fn replacements_are_not_applied_to_sent_objects() {
    for format in Format::ALL {
        let [(result, _), _] = compare(format, |f| {
            git::run(&f.client, &["checkout", "--quiet", "-b", "alt", &f.c1]);
            let alt = git::commit(&f.client, "z", "z\n", "alt");
            git::run(&f.client, &["checkout", "--quiet", "main"]);
            git::run(&f.client, &["branch", "--quiet", "-D", "alt"]);
            git::run(&f.client, &["replace", &f.c2, &alt]);
            (f.named(), f.c2.clone())
        });
        assert_eq!(result, PushResult::Ok, "{format:?}");
    }
}

/// Objects stored as deltas are sent, including a delta whose base the remote does not get.
#[test]
fn objects_in_packs_are_sent_without_thin_deltas() {
    // Each version appends lines, so the newest blob is the largest and git uses it as the base.
    fn big(version: usize) -> String {
        (0..2000 + version * 10)
            .map(|n| format!("line {n} with enough constant text to make deltas worthwhile\n"))
            .collect()
    }
    for format in Format::ALL {
        let [(result, _), _] = compare(format, |f| {
            let c = &f.client;
            git::commit(c, "big", &big(1), "v1");
            let v2 = git::commit(c, "big", &big(2), "v2");
            let v3 = git::commit(c, "big", &big(3), "v3");
            git::run(c, &["branch", "later", &v3]);
            git::run(c, &["reset", "--quiet", "--hard", &v2]);
            git::run(c, &["repack", "-adfq"]);
            // The pushed blob of v2 must be a delta against the blob of v3, which is not pushed.
            let v2_blob = git::run(c, &["rev-parse", &format!("{v2}:big")]);
            let v3_blob = git::run(c, &["rev-parse", &format!("{v3}:big")]);
            let pack_dir = c.join(".git/objects/pack");
            let index = std::fs::read_dir(&pack_dir)
                .expect("pack directory exists")
                .map(|entry| entry.expect("readable directory entry").path())
                .find(|path| path.extension().is_some_and(|ext| ext == "idx"))
                .expect("repack wrote a pack");
            let layout = git::run(c, &["verify-pack", "-v", path(&index)]);
            let v2_line = layout
                .lines()
                .find(|line| line.starts_with(&v2_blob))
                .expect("blob of v2 is packed");
            assert!(
                v2_line.ends_with(&v3_blob),
                "blob of v2 is not a delta against v3: {v2_line}"
            );
            (f.named(), v2)
        });
        assert_eq!(result, PushResult::Ok, "{format:?}");
    }
}

/// A tag object as the new value is not supported yet.
#[test]
fn tag_object_as_new_value_is_unsupported() {
    for format in Format::ALL {
        let fixture = Fixture::new(format);
        let before = fixture.state();
        git::run(
            &fixture.client,
            &["tag", "-a", "-m", "m", "v1", &fixture.c2],
        );
        let tag = git::run(&fixture.client, &["rev-parse", "v1"]);
        let result = push_with_gitperoxide(
            &fixture.client,
            &fixture.named(),
            vec![push::Update {
                local: Some(gix::ObjectId::from_hex(tag.as_bytes()).expect("valid id")),
                remote_ref: MAIN.try_into().expect("valid ref name"),
                expect: push::Expect::FastForward,
            }],
        );
        assert!(
            matches!(result, Err(push::Error::Unsupported(_))),
            "{format:?}: {result:?}"
        );
        assert_eq!(fixture.state(), before, "{format:?}");
    }
}

/// Updates gitperoxide does not support yet fail before anything is sent.
#[test]
fn unsupported_updates_are_errors() {
    for format in Format::ALL {
        let fixture = Fixture::new(format);
        let before = fixture.state();
        let id = |hex: &str| gix::ObjectId::from_hex(hex.as_bytes()).expect("valid id");
        let update = |local: Option<&str>, remote_ref: &str, expect| push::Update {
            local: local.map(id),
            remote_ref: remote_ref.try_into().expect("valid ref name"),
            expect,
        };
        let c1 = Some(fixture.c1.as_str());
        let c2 = Some(fixture.c2.as_str());
        let cases: Vec<(&str, Vec<push::Update>)> = vec![
            ("no update", vec![]),
            (
                "new ref",
                vec![update(c2, "refs/heads/new", push::Expect::FastForward)],
            ),
            (
                "delete",
                vec![update(None, MAIN, push::Expect::FastForward)],
            ),
            ("force", vec![update(c2, MAIN, push::Expect::Force)]),
            (
                "exactly",
                vec![update(c2, MAIN, push::Expect::Exactly(id(&fixture.c1)))],
            ),
            ("absent", vec![update(c2, MAIN, push::Expect::Absent)]),
            (
                "several",
                vec![
                    update(c2, MAIN, push::Expect::FastForward),
                    update(c2, "refs/heads/other", push::Expect::FastForward),
                ],
            ),
            (
                "unchanged",
                vec![update(c1, MAIN, push::Expect::FastForward)],
            ),
        ];
        for (name, updates) in cases {
            let result = push_with_gitperoxide(&fixture.client, &fixture.named(), updates);
            assert!(
                matches!(result, Err(push::Error::Unsupported(_))),
                "{format:?} {name}: {result:?}"
            );
            assert_eq!(fixture.state(), before, "{format:?} {name}");
        }
    }
}

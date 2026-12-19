//! Push scenarios: each runs with the git CLI and with gitperoxide from the same initial state,
//! and the resulting state of both repositories is compared.

use std::path::{Path, PathBuf};

use gitperoxide::gix;
use gitperoxide::push;
use gitperoxide_testsuite::driver::{
    Driver, Expect, GitCli, Gitperoxide, PushRequest, PushResult, Rejection, Remote, UpdateSpec,
    push_with_gitperoxide, run_gitperoxide,
};
use gitperoxide_testsuite::git::{self, Format, ReflogLine, remote_reflogs};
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
        Fixture::create(format, false)
    }

    /// Like [`Fixture::new`], but the server's repository is empty and nothing was fetched.
    fn with_empty_server(format: Format) -> Fixture {
        Fixture::create(format, true)
    }

    fn create(format: Format, empty_server: bool) -> Fixture {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let client = dir.path().join("client");
        let root = dir.path().join("root");
        let srv = root.join("srv.git");
        git::init(&client, format, false);
        git::init(&srv, format, true);
        let c1 = git::commit(&client, "a", "a\n", "c1");
        if !empty_server {
            git::run(&client, &["push", "--quiet", path(&srv), "main"]);
        }

        let server = Server::start(&root);
        git::run(
            &client,
            &["remote", "add", "origin", &server.url("srv.git")],
        );
        if !empty_server {
            git::run(&client, &["fetch", "--quiet", "origin"]);
        }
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
                    "--format=%(objectname) %(refname) %(symref)",
                    "refs/remotes/",
                ],
            ),
            tracking: git::rev_parse(&self.client, TRACKING),
            tracking_reflog: git::last_reflog_message(&self.client, TRACKING),
            tracking_reflog_len: git::output(
                &self.client,
                &["reflog", "show", "--format=%gs", TRACKING],
            )
            .stdout
            .split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
            .count(),
            receive_pack_posts: self.server.receive_pack_posts(),
            remote_reflogs: remote_reflogs(&self.client),
            head_reflog: git::reflogs(&self.client.join(".git"))
                .into_iter()
                .filter(|line| line.name == "HEAD")
                .collect(),
            remote_messages: Vec::new(),
            posts: self
                .server
                .requested_capabilities()
                .into_iter()
                .zip(self.server.receive_pack_bodies())
                .map(|(capabilities, body)| {
                    let push_options = capabilities.iter().any(|c| c == "push-options");
                    let (shallow, options) = shallow_lines_and_options(&body, push_options);
                    Post {
                        push_options,
                        atomic: capabilities.iter().any(|c| c == "atomic"),
                        pack: body.windows(4).any(|w| w == b"PACK"),
                        shallow,
                        options,
                    }
                })
                .collect(),
        }
    }

    fn named(&self) -> Remote {
        Remote::Named("origin".into())
    }

    fn url(&self) -> Remote {
        Remote::Url(self.server.url("srv.git"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct State {
    server_refs: String,
    client_remote_refs: String,
    tracking: Option<String>,
    tracking_reflog: Option<String>,
    tracking_reflog_len: usize,
    receive_pack_posts: usize,
    /// For each reflog line of a ref below `refs/remotes/`: the ref, the previous and new values,
    /// and the message. Identity and time are left out, since gix reads neither from the
    /// environment the git CLI is given.
    remote_reflogs: Vec<ReflogLine>,
    /// The lines of the reflog of `HEAD`, without identity and time.
    head_reflog: Vec<ReflogLine>,
    /// The lines of the remote's messages, as the driver reported them.
    remote_messages: Vec<String>,
    /// What each receive-pack POST request carried.
    posts: Vec<Post>,
}

/// What a receive-pack POST request carried.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Post {
    /// The client requested the `push-options` capability.
    push_options: bool,
    /// The client requested the `atomic` capability.
    atomic: bool,
    /// The body contains a pack.
    pack: bool,
    /// The `shallow` lines before the commands.
    shallow: Vec<String>,
    /// The push options.
    options: Vec<String>,
}

/// The `shallow` lines and the push options of the body of a receive-pack request.
fn shallow_lines_and_options(body: &[u8], has_options: bool) -> (Vec<String>, Vec<String>) {
    // The packet lines up to the pack, with `None` for a flush packet.
    let mut lines: Vec<Option<String>> = Vec::new();
    let mut rest = body;
    while rest.len() >= 4 && !rest.starts_with(b"PACK") {
        let Some(len) = std::str::from_utf8(&rest[..4])
            .ok()
            .and_then(|len| usize::from_str_radix(len, 16).ok())
        else {
            break;
        };
        if len == 0 {
            lines.push(None);
            rest = &rest[4..];
            continue;
        }
        if len < 4 || len > rest.len() {
            break;
        }
        lines.push(Some(String::from_utf8_lossy(&rest[4..len]).into_owned()));
        rest = &rest[len..];
    }
    let mut sections = lines.split(Option::is_none);
    let commands = sections.next().unwrap_or_default();
    let shallow = commands
        .iter()
        .flatten()
        .filter(|line| line.starts_with("shallow "))
        .cloned()
        .collect();
    let options = if has_options {
        sections
            .next()
            .unwrap_or_default()
            .iter()
            .flatten()
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    (shallow, options)
}

/// Why the push failed, if it did.
fn error(result: &Result<push::Outcome, push::Failure>) -> Option<&push::Error> {
    result.as_ref().err().map(|failure| &*failure.error)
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
    compare_with(format, Fixture::new, remote_ref, Expect::FastForward, setup)
}

/// Like [`compare`], with the fixture made by `fixture`, pushing to `remote_ref` under `expect`.
fn compare_with(
    format: Format,
    fixture: fn(Format) -> Fixture,
    remote_ref: &str,
    expect: Expect,
    setup: impl Fn(&Fixture) -> (Remote, String),
) -> [(PushResult, State); 2] {
    compare_masked(format, fixture, remote_ref, expect, &[], setup)
}

/// Like [`compare_with`], but the previous values of the reflog lines of `masked` refs are not
/// compared, for cases where gitperoxide is known to record a zero previous value.
fn compare_masked(
    format: Format,
    fixture: fn(Format) -> Fixture,
    remote_ref: &str,
    expect: Expect,
    masked: &[&str],
    setup: impl Fn(&Fixture) -> (Remote, String),
) -> [(PushResult, State); 2] {
    compare_full(format, fixture, remote_ref, masked, |f| {
        let (remote, local) = setup(f);
        (remote, local, expect.clone())
    })
}

/// Like [`compare_masked`], with `setup` also returning the expectation, for expected values that
/// the setup creates.
fn compare_full(
    format: Format,
    fixture: fn(Format) -> Fixture,
    remote_ref: &str,
    masked: &[&str],
    setup: impl Fn(&Fixture) -> (Remote, String, Expect),
) -> [(PushResult, State); 2] {
    compare_push(format, fixture, masked, |f| {
        let (remote, local, expect) = setup(f);
        PushRequest::new(remote, vec![UpdateSpec::new(&local, remote_ref, expect)])
    })
    .map(|(mut results, state)| (results.pop().expect("one result"), state))
}

/// Run the push `setup` returns with both drivers from fresh fixtures made by `fixture`, and
/// return the results per update and the resulting states, after checking that they agree.
///
/// The previous values of the reflog lines of `masked` refs are not compared, for cases where
/// gitperoxide is known to record a zero previous value. Messages of failed pushes are not
/// compared either.
fn compare_push(
    format: Format,
    fixture: fn(Format) -> Fixture,
    masked: &[&str],
    setup: impl Fn(&Fixture) -> PushRequest,
) -> [(Vec<PushResult>, State); 2] {
    let drivers: [&dyn Driver; 2] = [&GitCli, &Gitperoxide];
    let results = drivers.map(|driver| {
        let fixture = fixture(format);
        let request = setup(&fixture);
        let report = driver.push_all(&fixture.client, &request);
        let mut state = fixture.state();
        state.remote_messages = report.remote_messages.clone();
        for line in &mut state.remote_reflogs {
            if masked.contains(&line.name.as_str()) {
                line.previous.clear();
            }
        }
        (report.single(), state)
    });
    let comparable = |(results, state): &(Vec<PushResult>, State)| {
        let results: Vec<PushResult> = results
            .iter()
            .map(|result| match result {
                PushResult::Error(_) => PushResult::Error(String::new()),
                other => other.clone(),
            })
            .collect();
        (results, state.clone())
    };
    assert_eq!(
        comparable(&results[0]),
        comparable(&results[1]),
        "{format:?}: {} and {} disagree:\n{:#?}",
        drivers[0].name(),
        drivers[1].name(),
        results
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

/// Updates gitperoxide does not support fail before any update is sent.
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
        let c2 = Some(fixture.c2.as_str());
        let tree = git::run(&fixture.client, &["rev-parse", "HEAD^{tree}"]);
        let tree_tag = tag_of_tree(&fixture.client);
        let cases: Vec<(&str, Vec<push::Update>)> = vec![
            (
                "tree as new value under force",
                vec![update(Some(&tree), MAIN, push::Expect::Force)],
            ),
            (
                "tree as new value",
                vec![update(
                    Some(&tree),
                    "refs/heads/new",
                    push::Expect::FastForward,
                )],
            ),
            (
                "tag of a tree as new value",
                vec![update(
                    Some(&tree_tag),
                    "refs/tags/tt",
                    push::Expect::FastForward,
                )],
            ),
            (
                "several, one with a tree as new value",
                vec![
                    update(c2, MAIN, push::Expect::FastForward),
                    update(Some(&tree), "refs/heads/new", push::Expect::FastForward),
                ],
            ),
        ];
        for (name, updates) in cases {
            let result = push_with_gitperoxide(&fixture.client, &fixture.named(), updates);
            assert!(
                matches!(error(&result), Some(push::Error::Unsupported(_))),
                "{format:?} {name}: {result:?}"
            );
            assert_eq!(fixture.state(), before, "{format:?} {name}");
        }
    }
}

/// Malformed pushes fail before connecting.
#[test]
fn invalid_pushes_are_errors() {
    for format in Format::ALL {
        let fixture = Fixture::new(format);
        let before = fixture.state();
        let c2 = gix::ObjectId::from_hex(fixture.c2.as_bytes()).expect("valid id");
        let update = |local: Option<gix::ObjectId>, remote_ref: &str| push::Update {
            local,
            remote_ref: remote_ref.try_into().expect("valid ref name"),
            expect: push::Expect::FastForward,
        };
        type Configure = fn(push::Prepare<'_>) -> push::Prepare<'_>;
        let cases: Vec<(&str, Vec<push::Update>, Configure)> = vec![
            ("no update", vec![], |p| p),
            (
                "the same ref twice",
                vec![update(Some(c2), MAIN), update(Some(c2), MAIN)],
                |p| p,
            ),
            (
                "an update and a deletion of the same ref",
                vec![
                    update(Some(c2), "refs/heads/x"),
                    update(None, "refs/heads/x"),
                ],
                |p| p,
            ),
            (
                "a push option with a newline",
                vec![update(Some(c2), MAIN)],
                |p| p.push_options(["a\nb"]),
            ),
            (
                "a push option longer than a packet line",
                vec![update(Some(c2), MAIN)],
                |p| p.push_options(["x".repeat(65517)]),
            ),
        ];
        for (name, updates, configure) in cases {
            let requests = fixture.server.requests().len();
            let result = run_gitperoxide(
                &fixture.client,
                &fixture.named(),
                updates,
                configure,
                &mut gix::progress::Discard,
            );
            assert!(
                matches!(error(&result), Some(push::Error::InvalidUpdate(_))),
                "{format:?} {name}: {result:?}"
            );
            assert_eq!(
                fixture.server.requests().len(),
                requests,
                "{format:?} {name}: the remote was contacted"
            );
            assert_eq!(fixture.state(), before, "{format:?} {name}");
        }
    }
}

/// Create an annotated tag object pointing to the tree of `HEAD`, without a ref, and return its id.
fn tag_of_tree(repo: &Path) -> String {
    let tree = git::run(repo, &["rev-parse", "HEAD^{tree}"]);
    let content = format!(
        "object {tree}\ntype tree\ntag tt\ntagger {} <{}> 1700000000 +0000\n\nm\n",
        git::NAME,
        git::EMAIL
    );
    let file = repo.join("tag-content");
    std::fs::write(&file, content).expect("write tag content");
    git::run(repo, &["hash-object", "-t", "tag", "-w", path(&file)])
}

/// Changes a fixture before the push.
type Prepare = fn(&Fixture);
/// Prepares a fixture and returns the object to push.
type MakeLocal = fn(&Fixture) -> String;

/// Run a comparison for `remote_ref` and `expect` with the default fixture.
fn compare_expect(
    format: Format,
    remote_ref: &str,
    expect: Expect,
    setup: impl Fn(&Fixture) -> (Remote, String),
) -> [(PushResult, State); 2] {
    compare_with(format, Fixture::new, remote_ref, expect, setup)
}

#[test]
fn new_branch_is_created() {
    for format in Format::ALL {
        let null = null_hex(format);
        for expect in [
            Expect::FastForward,
            Expect::Absent,
            Expect::Force,
            Expect::Exactly(null),
        ] {
            let [(result, state), _] =
                compare_expect(format, "refs/heads/new", expect.clone(), |f| {
                    (f.named(), f.c2.clone())
                });
            assert_eq!(result, PushResult::Ok, "{format:?} {expect:?}");
            assert!(
                state
                    .client_remote_refs
                    .lines()
                    .any(|line| line.ends_with(" refs/remotes/origin/new")),
                "{format:?} {expect:?}: {state:?}"
            );
        }
    }
}

#[test]
fn new_ref_in_other_namespace_is_created() {
    for format in Format::ALL {
        let [(result, state), _] =
            compare_ref(format, "refs/custom/x", |f| (f.url(), f.c2.clone()));
        assert_eq!(result, PushResult::Ok, "{format:?}");
        assert!(state.server_refs.contains(" refs/custom/x"), "{format:?}");
    }
}

#[test]
fn first_push_to_an_empty_repository() {
    for format in Format::ALL {
        for expect in [Expect::FastForward, Expect::Absent] {
            let [(result, state), _] = compare_with(
                format,
                Fixture::with_empty_server,
                MAIN,
                expect.clone(),
                |f| (f.named(), f.c2.clone()),
            );
            assert_eq!(result, PushResult::Ok, "{format:?} {expect:?}");
            assert_eq!(state.receive_pack_posts, 1, "{format:?} {expect:?}");
            assert_eq!(state.tracking_reflog.as_deref(), Some("update by push"));
        }
    }
}

#[test]
fn up_to_date_sends_nothing_and_aligns_the_tracking_ref() {
    for format in Format::ALL {
        let cases: [(&str, Prepare); 3] = [
            ("tracking ref missing", |f| {
                f.push_from_client_directly(&format!("{}:{MAIN}", f.c2));
                git::run(&f.client, &["update-ref", "-d", TRACKING]);
            }),
            ("tracking ref stale", |f| {
                f.push_from_client_directly(&format!("{}:{MAIN}", f.c2));
            }),
            ("tracking ref equal", |f| {
                f.push_from_client_directly(&format!("{}:{MAIN}", f.c2));
                git::run(&f.client, &["fetch", "--quiet", "origin"]);
            }),
        ];
        for (name, prepare) in cases {
            // Up to date is decided before the lease, so a lease on another value does not matter.
            let c1 = Fixture::new(format).c1;
            for expect in [
                Expect::FastForward,
                Expect::Absent,
                Expect::Force,
                Expect::Exactly(c1),
                Expect::Exactly(null_hex(format)),
            ] {
                let [(result, state), _] = compare_expect(format, MAIN, expect.clone(), |f| {
                    prepare(f);
                    (f.named(), f.c2.clone())
                });
                assert_eq!(result, PushResult::UpToDate, "{format:?} {name} {expect:?}");
                assert_eq!(state.receive_pack_posts, 0, "{format:?} {name} {expect:?}");
                assert_eq!(
                    state.tracking.as_deref(),
                    Some(Fixture::new(format).c2.as_str())
                );
            }
        }
    }
}

#[test]
fn absent_is_rejected_as_stale_when_the_remote_has_another_value() {
    for format in Format::ALL {
        // An existing branch, an existing tag, and a remote value not known locally: in git's
        // order, the lease is checked before the tag and fetch-first rules.
        let cases: [(&str, &str, Prepare); 3] = [
            ("existing branch", MAIN, |_| {}),
            ("existing tag", "refs/tags/t", |f| {
                f.push_from_client_directly(&format!("{}:refs/tags/t", f.c1));
            }),
            ("unknown remote value", MAIN, |f| {
                let parent = f.client.parent().expect("has parent");
                let other = parent.join("other");
                git::run(parent, &["clone", "--quiet", path(&f.srv), path(&other)]);
                git::commit(&other, "d", "d\n", "elsewhere");
                git::run(&other, &["push", "--quiet", "origin", "main"]);
            }),
        ];
        for (name, remote_ref, prepare) in cases {
            let [(result, state), _] = compare_expect(format, remote_ref, Expect::Absent, |f| {
                prepare(f);
                (f.named(), f.c2.clone())
            });
            assert_eq!(
                result,
                PushResult::Rejected(Rejection::Stale),
                "{format:?} {name}"
            );
            assert_eq!(state.receive_pack_posts, 0, "{format:?} {name}");
        }
    }
}

#[test]
fn existing_tag_with_the_same_value_is_up_to_date() {
    for format in Format::ALL {
        let [(result, state), _] = compare_ref(format, "refs/tags/t", |f| {
            f.push_from_client_directly(&format!("{}:refs/tags/t", f.c1));
            (f.named(), f.c1.clone())
        });
        assert_eq!(result, PushResult::UpToDate, "{format:?}");
        assert_eq!(state.receive_pack_posts, 0, "{format:?}");
    }
}

#[test]
fn new_tags_are_created() {
    for format in Format::ALL {
        let cases: [(&str, MakeLocal); 4] = [
            ("lightweight tag", |f| f.c2.clone()),
            ("annotated tag of a commit the remote lacks", |f| {
                git::run(&f.client, &["tag", "-a", "-m", "m", "v1", &f.c2]);
                git::run(&f.client, &["rev-parse", "v1"])
            }),
            ("annotated tag of a commit the remote has", |f| {
                git::run(&f.client, &["tag", "-a", "-m", "m", "v1", &f.c1]);
                git::run(&f.client, &["rev-parse", "v1"])
            }),
            ("tag of a tag", |f| {
                git::run(&f.client, &["tag", "-a", "-m", "inner", "inner", &f.c2]);
                git::run(&f.client, &["tag", "-a", "-m", "outer", "v1", "inner"]);
                git::run(&f.client, &["rev-parse", "v1"])
            }),
        ];
        for (name, make) in cases {
            let [(result, state), _] = compare_ref(format, "refs/tags/v1", |f| {
                let local = make(f);
                (f.named(), local)
            });
            assert_eq!(result, PushResult::Ok, "{format:?} {name}");
            assert!(
                state.server_refs.contains(" refs/tags/v1"),
                "{format:?} {name}"
            );
        }
    }
}

#[test]
fn remote_refuses_an_annotated_tag_as_a_branch() {
    for format in Format::ALL {
        let [(result, state), _] = compare_ref(format, "refs/heads/new", |f| {
            git::run(&f.client, &["tag", "-a", "-m", "m", "v1", &f.c2]);
            (f.named(), git::run(&f.client, &["rev-parse", "v1"]))
        });
        assert!(
            matches!(result, PushResult::Rejected(Rejection::Remote(_))),
            "{format:?}: {result:?}"
        );
        assert!(!state.server_refs.contains("refs/heads/new"), "{format:?}");
    }
}

#[test]
fn ref_names_outside_refs_are_errors() {
    for format in Format::ALL {
        let fixture = Fixture::new(format);
        let before = fixture.state();
        let result = push_with_gitperoxide(
            &fixture.client,
            &fixture.named(),
            vec![push::Update {
                local: Some(gix::ObjectId::from_hex(fixture.c2.as_bytes()).expect("valid id")),
                remote_ref: "HEAD".try_into().expect("valid ref name"),
                expect: push::Expect::FastForward,
            }],
        );
        assert!(
            matches!(error(&result), Some(push::Error::InvalidRefName(_))),
            "{format:?}: {result:?}"
        );
        assert_eq!(fixture.state(), before, "{format:?}");
    }
}

/// Create `name` at `c1` as a packed ref without a reflog, as `git clone` leaves remote-tracking
/// refs.
fn create_packed_without_reflog(f: &Fixture, name: &str) {
    git::run(
        &f.client,
        &[
            "-c",
            "core.logAllRefUpdates=false",
            "update-ref",
            name,
            &f.c1,
        ],
    );
    git::run(&f.client, &["pack-refs", "--all"]);
    assert!(
        git::last_reflog_message(&f.client, name).is_none(),
        "{name} has no reflog"
    );
}

/// When the remote accepted an update but the remote-tracking ref cannot be created because of a
/// name conflict, the push succeeds, the failure is reported, and no conflicting refs appear.
#[test]
fn tracking_ref_name_conflicts_do_not_fail_the_push() {
    let cases: [(&str, &str, Prepare); 4] = [
        ("loose ref is a directory of it", "refs/heads/a/b", |f| {
            git::run(&f.client, &["update-ref", "refs/remotes/origin/a", &f.c1]);
        }),
        ("packed ref is a directory of it", "refs/heads/a/b", |f| {
            create_packed_without_reflog(f, "refs/remotes/origin/a");
        }),
        ("packed ref is below it", "refs/heads/x", |f| {
            create_packed_without_reflog(f, "refs/remotes/origin/x/y");
        }),
        ("up to date with a packed conflict", "refs/heads/a/b", |f| {
            f.push_from_client_directly(&format!("{}:refs/heads/a/b", f.c2));
            create_packed_without_reflog(f, "refs/remotes/origin/a");
        }),
    ];
    for format in Format::ALL {
        for (name, remote_ref, prepare) in cases {
            let [(result, state), _] = compare_ref(format, remote_ref, |f| {
                prepare(f);
                (f.named(), f.c2.clone())
            });
            assert!(
                matches!(result, PushResult::Ok | PushResult::UpToDate),
                "{format:?} {name}: {result:?}"
            );
            let tracking = remote_ref.replace("refs/heads/", "refs/remotes/origin/");
            assert!(
                !state
                    .client_remote_refs
                    .lines()
                    .any(|line| line.ends_with(&format!(" {tracking}"))),
                "{format:?} {name}: {state:?}"
            );

            let fixture = Fixture::new(format);
            prepare(&fixture);
            let outcome = push_with_gitperoxide(
                &fixture.client,
                &fixture.named(),
                vec![push::Update {
                    local: Some(gix::ObjectId::from_hex(fixture.c2.as_bytes()).expect("valid id")),
                    remote_ref: remote_ref.try_into().expect("valid ref name"),
                    expect: push::Expect::FastForward,
                }],
            )
            .expect("the push succeeds");
            assert!(
                outcome.destinations[0].updates[0]
                    .tracking_ref_error
                    .is_some(),
                "{format:?} {name}: {outcome:?}"
            );
        }
    }
}

/// A symbolic remote-tracking ref is followed, as git does, instead of being overwritten.
#[test]
fn symbolic_tracking_refs_are_followed() {
    let cases: [(&str, &str, Prepare); 3] = [
        // A clone's `origin/HEAD` points to `origin/main`; the remote branch is named `HEAD`.
        ("origin/HEAD", "refs/heads/HEAD", |f| {
            git::run(
                &f.client,
                &["symbolic-ref", "refs/remotes/origin/HEAD", TRACKING],
            );
        }),
        ("hand-made symbolic ref", "refs/heads/sym", |f| {
            git::run(
                &f.client,
                &["symbolic-ref", "refs/remotes/origin/sym", TRACKING],
            );
        }),
        (
            "hand-made symbolic ref, up to date",
            "refs/heads/sym",
            |f| {
                git::run(
                    &f.client,
                    &["symbolic-ref", "refs/remotes/origin/sym", TRACKING],
                );
                f.push_from_client_directly(&format!("{}:refs/heads/sym", f.c2));
            },
        ),
    ];
    for format in Format::ALL {
        for (name, remote_ref, prepare) in cases {
            let [(result, state), _] = compare_ref(format, remote_ref, |f| {
                prepare(f);
                (f.named(), f.c2.clone())
            });
            assert!(
                matches!(result, PushResult::Ok | PushResult::UpToDate),
                "{format:?} {name}: {result:?}"
            );
            let symbolic = remote_ref.replace("refs/heads/", "refs/remotes/origin/");
            assert!(
                state
                    .client_remote_refs
                    .lines()
                    .any(|line| line.ends_with(&format!(" {symbolic} {TRACKING}"))),
                "{format:?} {name}: {state:?}"
            );
        }
    }
}

#[test]
fn tag_of_a_tree_onto_an_existing_branch_needs_force() {
    for format in Format::ALL {
        let [(result, state), _] =
            compare_ref(format, MAIN, |f| (f.named(), tag_of_tree(&f.client)));
        assert_eq!(
            result,
            PushResult::Rejected(Rejection::NeedsForce),
            "{format:?}"
        );
        assert_eq!(state.receive_pack_posts, 0, "{format:?}");
    }
}

#[test]
fn remote_refuses_a_tag_object_onto_an_existing_branch() {
    for format in Format::ALL {
        let [(result, _), _] = compare_ref(format, MAIN, |f| {
            git::run(&f.client, &["tag", "-a", "-m", "m", "v1", &f.c2]);
            (f.named(), git::run(&f.client, &["rev-parse", "v1"]))
        });
        assert!(
            matches!(result, PushResult::Rejected(Rejection::Remote(_))),
            "{format:?}: {result:?}"
        );
    }
}

/// Create a chain of `levels` symbolic refs `refs/remotes/origin/s<levels>` -> ... -> `s1` -> `target`.
fn symbolic_chain(f: &Fixture, levels: usize, target: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut previous = target.to_owned();
    for level in 1..=levels {
        let name = format!("refs/remotes/origin/s{level}");
        git::run(&f.client, &["symbolic-ref", &name, &previous]);
        names.push(name.clone());
        previous = name;
    }
    names
}

/// Updating through a chain of symbolic remote-tracking refs, compared with git including the
/// reflog lines of every ref in the chain.
#[test]
fn chains_of_symbolic_tracking_refs() {
    for format in Format::ALL {
        for levels in [1, 2, 4, 5, 6] {
            let top = format!("refs/heads/s{levels}");
            let [(result, state), _] = compare_ref(format, &top, |f| {
                symbolic_chain(f, levels, TRACKING);
                (f.named(), f.c2.clone())
            });
            assert_eq!(result, PushResult::Ok, "{format:?} {levels} levels");
            assert_eq!(
                state.tracking.as_deref(),
                Some(Fixture::new(format).c2.as_str()),
                "{format:?} {levels} levels"
            );
        }
    }
}

#[test]
fn up_to_date_through_a_symbolic_tracking_ref_writes_reflog_lines() {
    for format in Format::ALL {
        let [(result, state), _] = compare_ref(format, "refs/heads/s2", |f| {
            symbolic_chain(f, 2, TRACKING);
            git::run(&f.client, &["update-ref", TRACKING, &f.c2]);
            f.push_from_client_directly(&format!("{}:refs/heads/s2", f.c2));
            (f.named(), f.c2.clone())
        });
        assert_eq!(result, PushResult::UpToDate, "{format:?}");
        let pushes = state
            .remote_reflogs
            .iter()
            .filter(|line| line.message == "update by push")
            .map(|line| line.name.as_str())
            .collect::<Vec<_>>();
        assert!(
            pushes.contains(&"refs/remotes/origin/s1")
                && pushes.contains(&"refs/remotes/origin/s2"),
            "{format:?}: {state:?}"
        );
    }
}

#[test]
fn symbolic_tracking_ref_cycles_and_dangling_targets() {
    let cases: [(&str, &str, Prepare); 2] = [
        ("cycle", "refs/heads/s1", |f| {
            git::run(
                &f.client,
                &[
                    "symbolic-ref",
                    "refs/remotes/origin/s1",
                    "refs/remotes/origin/s2",
                ],
            );
            git::run(
                &f.client,
                &[
                    "symbolic-ref",
                    "refs/remotes/origin/s2",
                    "refs/remotes/origin/s1",
                ],
            );
        }),
        ("dangling", "refs/heads/s1", |f| {
            git::run(
                &f.client,
                &[
                    "symbolic-ref",
                    "refs/remotes/origin/s1",
                    "refs/remotes/origin/missing",
                ],
            );
        }),
    ];
    for format in Format::ALL {
        for (name, remote_ref, prepare) in cases {
            let [(result, _), _] = compare_ref(format, remote_ref, |f| {
                prepare(f);
                (f.named(), f.c2.clone())
            });
            assert_eq!(result, PushResult::Ok, "{format:?} {name}");
        }
        let fixture = Fixture::new(format);
        (cases[0].2)(&fixture);
        let outcome = push_with_gitperoxide(
            &fixture.client,
            &fixture.named(),
            vec![push::Update {
                local: Some(gix::ObjectId::from_hex(fixture.c2.as_bytes()).expect("valid id")),
                remote_ref: "refs/heads/s1".try_into().expect("valid ref name"),
                expect: push::Expect::FastForward,
            }],
        )
        .expect("the push succeeds");
        assert!(
            outcome.destinations[0].updates[0]
                .tracking_ref_error
                .is_some(),
            "{format:?} cycle: {outcome:?}"
        );
    }
}

/// The null object id of `format` in hexadecimal.
fn null_hex(format: Format) -> String {
    let len = match format {
        Format::Sha1 => 40,
        Format::Sha256 => 64,
    };
    "0".repeat(len)
}

/// Install `script` as the server's hook `name`.
fn set_server_hook(f: &Fixture, name: &str, script: &str) {
    let hook = f.srv.join("hooks").join(name);
    std::fs::create_dir_all(hook.parent().expect("has parent")).expect("create hooks directory");
    std::fs::write(&hook, format!("#!/bin/sh\n{script}\n")).expect("write hook");
    make_executable(&hook);
}

#[cfg(unix)]
fn make_executable(script: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o755))
        .expect("make executable");
}

/// Git for Windows runs hooks without an executable bit.
#[cfg(not(unix))]
fn make_executable(_script: &Path) {}

/// Let the server's `main` diverge from the client's: it moves to a sibling of `c2`, which the
/// client fetches. Returns the sibling.
fn diverge(f: &Fixture) -> String {
    git::run(&f.client, &["checkout", "--quiet", "-b", "side", &f.c1]);
    let side = git::commit(&f.client, "c", "c\n", "side");
    git::run(&f.client, &["checkout", "--quiet", "main"]);
    f.push_from_client_directly(&format!("{side}:{MAIN}"));
    git::run(&f.client, &["fetch", "--quiet", "origin"]);
    side
}

/// Move the server's `main` to a commit the client does not have. Returns that commit.
fn move_elsewhere(f: &Fixture) -> String {
    let parent = f.client.parent().expect("has parent");
    let other = parent.join("other");
    git::run(parent, &["clone", "--quiet", path(&f.srv), path(&other)]);
    let elsewhere = git::commit(&other, "d", "d\n", "elsewhere");
    git::run(&other, &["push", "--quiet", "origin", "main"]);
    elsewhere
}

/// Prepares a fixture and returns the remote's value of the pushed ref.
type RemoteValue = fn(&Fixture) -> String;

/// Remote values a fast-forward push of `c2` is rejected for: the remote ref, and how to set it.
fn values_needing_force() -> [(&'static str, &'static str, RemoteValue); 3] {
    [
        ("non-fast-forward", MAIN, diverge),
        ("existing tag", "refs/tags/t", |f| {
            f.push_from_client_directly(&format!("{}:refs/tags/t", f.c1));
            f.c1.clone()
        }),
        ("unknown remote value", MAIN, move_elsewhere),
    ]
}

#[test]
fn force_overrides_the_fast_forward_rules() {
    for format in Format::ALL {
        for (name, remote_ref, prepare) in values_needing_force() {
            let [(result, state), _] = compare_full(format, Fixture::new, remote_ref, &[], |f| {
                prepare(f);
                (f.named(), f.c2.clone(), Expect::Force)
            });
            assert_eq!(result, PushResult::Ok, "{format:?} {name}");
            let c2 = Fixture::new(format).c2;
            assert!(
                state.server_refs.contains(&format!("{c2} {remote_ref}")),
                "{format:?} {name}: {state:?}"
            );
        }
    }
}

#[test]
fn matching_lease_overrides_the_fast_forward_rules() {
    for format in Format::ALL {
        for (name, remote_ref, prepare) in values_needing_force() {
            let [(result, state), _] = compare_full(format, Fixture::new, remote_ref, &[], |f| {
                let old = prepare(f);
                (f.named(), f.c2.clone(), Expect::Exactly(old))
            });
            assert_eq!(result, PushResult::Ok, "{format:?} {name}");
            let c2 = Fixture::new(format).c2;
            assert!(
                state.server_refs.contains(&format!("{c2} {remote_ref}")),
                "{format:?} {name}: {state:?}"
            );
        }
    }
}

#[test]
fn lease_on_another_value_is_rejected_as_stale() {
    for format in Format::ALL {
        // Each case: the remote ref, and the object to push and the expected value.
        type Case = fn(&Fixture) -> (String, String);
        let cases: [(&str, &str, Case); 4] = [
            ("another value", MAIN, |f| {
                let tree = git::run(&f.client, &["rev-parse", "HEAD^{tree}"]);
                (f.c2.clone(), tree)
            }),
            ("missing ref", "refs/heads/new", |f| {
                (f.c2.clone(), f.c1.clone())
            }),
            ("null id on an existing ref", MAIN, |f| {
                (f.c2.clone(), "0".repeat(f.c1.len()))
            }),
            // The lease is checked before the new value is looked at.
            ("tree as new value", MAIN, |f| {
                let tree = git::run(&f.client, &["rev-parse", "HEAD^{tree}"]);
                (tree, f.c2.clone())
            }),
        ];
        for (name, remote_ref, case) in cases {
            let [(result, state), _] = compare_full(format, Fixture::new, remote_ref, &[], |f| {
                let (local, old) = case(f);
                (f.named(), local, Expect::Exactly(old))
            });
            assert_eq!(
                result,
                PushResult::Rejected(Rejection::Stale),
                "{format:?} {name}"
            );
            assert_eq!(state.receive_pack_posts, 0, "{format:?} {name}");
        }
    }
}

#[test]
fn expected_values_of_another_object_format_are_errors() {
    for format in Format::ALL {
        let fixture = Fixture::new(format);
        let before = fixture.state();
        let other = match format {
            Format::Sha1 => "a".repeat(64),
            Format::Sha256 => "a".repeat(40),
        };
        let update = push::Update {
            local: Some(gix::ObjectId::from_hex(fixture.c2.as_bytes()).expect("valid id")),
            remote_ref: MAIN.try_into().expect("valid ref name"),
            expect: push::Expect::Exactly(
                gix::ObjectId::from_hex(other.as_bytes()).expect("valid id"),
            ),
        };
        let requests = fixture.server.requests().len();
        let result = push_with_gitperoxide(&fixture.client, &fixture.named(), vec![update]);
        assert!(
            matches!(error(&result), Some(push::Error::InvalidUpdate(_))),
            "{format:?}: {result:?}"
        );
        assert_eq!(
            fixture.server.requests().len(),
            requests,
            "{format:?}: the remote was contacted"
        );
        assert_eq!(fixture.state(), before, "{format:?}");
    }
}

/// Forced updates the remote refuses leave the remote and the remote-tracking ref unchanged.
#[test]
fn remote_refusals_of_forced_updates() {
    for format in Format::ALL {
        let cases: [(&str, Prepare, &str); 4] = [
            (
                "pre-receive hook",
                |f| set_server_hook(f, "pre-receive", "exit 1"),
                "pre-receive hook declined",
            ),
            (
                "update hook",
                |f| set_server_hook(f, "update", "exit 1"),
                "hook declined",
            ),
            (
                "non-fast-forward denied",
                |f| {
                    diverge(f);
                    git::run(&f.srv, &["config", "receive.denyNonFastForwards", "true"]);
                },
                "non-fast-forward",
            ),
            (
                "remote ref moved after the advertisement",
                |f| {
                    let c1_tree = git::run(&f.srv, &["rev-parse", "refs/heads/main^{tree}"]);
                    let moved = git::run(
                        &f.srv,
                        &[
                            "commit-tree",
                            "-p",
                            "refs/heads/main",
                            "-m",
                            "moved",
                            &c1_tree,
                        ],
                    );
                    set_server_hook(
                        f,
                        "update",
                        &format!("git update-ref refs/heads/main {moved}"),
                    );
                },
                "incorrect old value provided",
            ),
        ];
        for (name, prepare, reason) in cases {
            let [(result, state), _] = compare_full(format, Fixture::new, MAIN, &[], |f| {
                prepare(f);
                (f.named(), f.c2.clone(), Expect::Force)
            });
            assert_eq!(
                result,
                PushResult::Rejected(Rejection::Remote(reason.to_owned())),
                "{format:?} {name}"
            );
            assert!(
                !state
                    .server_refs
                    .contains(&format!("{} {MAIN}", Fixture::new(format).c2)),
                "{format:?} {name}: {state:?}"
            );
            assert_ne!(
                state.tracking.as_deref(),
                Some(Fixture::new(format).c2.as_str()),
                "{format:?} {name}"
            );
        }
    }
}

/// `receive.denyNonFastForwards` applies to branches only.
#[test]
fn forced_tag_updates_pass_a_remote_denying_non_fast_forwards() {
    for format in Format::ALL {
        let [(result, _), _] = compare_full(format, Fixture::new, "refs/tags/t", &[], |f| {
            git::run(&f.client, &["checkout", "--quiet", "-b", "side", &f.c1]);
            let side = git::commit(&f.client, "c", "c\n", "side");
            git::run(&f.client, &["checkout", "--quiet", "main"]);
            f.push_from_client_directly(&format!("{side}:refs/tags/t"));
            git::run(&f.srv, &["config", "receive.denyNonFastForwards", "true"]);
            (f.named(), f.c2.clone(), Expect::Force)
        });
        assert_eq!(result, PushResult::Ok, "{format:?}");
    }
}

/// A commit on top of `c1` that the server does not have, without moving `main`.
fn sibling(f: &Fixture) -> String {
    git::run(&f.client, &["checkout", "--quiet", "-b", "sibling", &f.c1]);
    let sibling = git::commit(&f.client, "s", "s\n", "sibling");
    git::run(&f.client, &["checkout", "--quiet", "main"]);
    sibling
}

/// Create `names` on the server at `c1` and fetch them, so the client tracks them.
fn remote_branches(f: &Fixture, names: &[&str]) {
    for name in names {
        f.push_from_client_directly(&format!("{}:{name}", f.c1));
    }
    git::run(&f.client, &["fetch", "--quiet", "origin"]);
}

/// Run git in `dir`, ignoring its output.
fn run_ok(dir: &Path, args: &[&str]) {
    git::run(dir, args);
}

/// Whether one of `lines`, each `<object id> <ref name> ...`, names `name`.
fn names_ref(lines: &str, name: &str) -> bool {
    lines
        .lines()
        .any(|line| line.split(' ').nth(1) == Some(name))
}

#[test]
fn remote_messages_reach_progress() {
    for format in Format::ALL {
        let [(results, state), _] = compare_push(format, Fixture::new, &[], |f| {
            set_server_hook(
                f,
                "pre-receive",
                "echo out; echo err >&2; echo; printf 'x%.0s' $(seq 300); echo; printf 'c\\rr\\n'; printf z",
            );
            PushRequest::new(
                f.named(),
                vec![UpdateSpec::new(&f.c2, MAIN, Expect::FastForward)],
            )
        });
        assert_eq!(results, [PushResult::Ok], "{format:?}");
        let long = "x".repeat(300);
        assert_eq!(
            state.remote_messages,
            ["out", "err", "", long.as_str(), "c", "r", "z"],
            "{format:?}"
        );
    }
}

#[test]
fn existing_refs_are_deleted() {
    for format in Format::ALL {
        let [(results, state), _] = compare_push(format, Fixture::new, &[], |f| {
            remote_branches(f, &["refs/heads/other", "refs/tags/t"]);
            PushRequest::new(
                f.named(),
                vec![
                    UpdateSpec::delete("refs/heads/other", Expect::FastForward),
                    UpdateSpec::delete("refs/tags/t", Expect::FastForward),
                ],
            )
        });
        assert_eq!(results, [PushResult::Ok, PushResult::Ok], "{format:?}");
        assert!(
            !state.server_refs.contains("refs/heads/other"),
            "{format:?}"
        );
        assert!(!state.server_refs.contains("refs/tags/t"), "{format:?}");
        assert!(
            !state
                .client_remote_refs
                .contains("refs/remotes/origin/other"),
            "{format:?}"
        );
        // A push of deletions only carries no pack.
        assert_eq!(
            state.posts,
            [Post {
                push_options: false,
                atomic: false,
                pack: false,
                shallow: Vec::new(),
                options: Vec::new(),
            }],
            "{format:?}"
        );
    }
}

/// The remote warns about deleting a ref it does not have and accepts it; the remote-tracking ref
/// is deleted.
#[test]
fn missing_refs_are_deleted() {
    for format in Format::ALL {
        let [(results, state), _] = compare_push(format, Fixture::new, &[], |f| {
            git::run(
                &f.client,
                &["update-ref", "refs/remotes/origin/nope", &f.c1],
            );
            PushRequest::new(
                f.named(),
                vec![UpdateSpec::delete("refs/heads/nope", Expect::FastForward)],
            )
        });
        assert_eq!(results, [PushResult::Ok], "{format:?}");
        assert!(
            !state
                .client_remote_refs
                .contains("refs/remotes/origin/nope"),
            "{format:?}"
        );
        assert!(!state.remote_messages.is_empty(), "{format:?}");
    }
}

#[test]
fn deletions_are_only_subject_to_the_lease() {
    for format in Format::ALL {
        let fixture = Fixture::new(format);
        let (c1, c2) = (fixture.c1.clone(), fixture.c2.clone());
        drop(fixture);
        let cases = [
            ("force", "refs/heads/other", Expect::Force, PushResult::Ok),
            (
                "matching lease",
                "refs/heads/other",
                Expect::Exactly(c1.clone()),
                PushResult::Ok,
            ),
            (
                "lease on another value",
                "refs/heads/other",
                Expect::Exactly(c2),
                PushResult::Rejected(Rejection::Stale),
            ),
            (
                "absent, but the ref exists",
                "refs/heads/other",
                Expect::Absent,
                PushResult::Rejected(Rejection::Stale),
            ),
            (
                "absent, and the ref is missing",
                "refs/heads/nope",
                Expect::Absent,
                PushResult::Ok,
            ),
            (
                "lease on a missing ref",
                "refs/heads/nope",
                Expect::Exactly(c1),
                PushResult::Rejected(Rejection::Stale),
            ),
        ];
        for (name, remote_ref, expect, expected) in cases {
            let [(results, _), _] = compare_push(format, Fixture::new, &[], |f| {
                remote_branches(f, &["refs/heads/other"]);
                PushRequest::new(
                    f.named(),
                    vec![UpdateSpec::delete(remote_ref, expect.clone())],
                )
            });
            assert_eq!(
                results,
                std::slice::from_ref(&expected),
                "{format:?} {name}"
            );
        }
    }
}

#[test]
fn packed_tracking_refs_are_deleted() {
    for format in Format::ALL {
        let [(results, state), _] = compare_push(format, Fixture::new, &[], |f| {
            remote_branches(f, &["refs/heads/other"]);
            git::run(&f.client, &["pack-refs", "--all"]);
            PushRequest::new(
                f.named(),
                vec![UpdateSpec::delete("refs/heads/other", Expect::FastForward)],
            )
        });
        assert_eq!(results, [PushResult::Ok], "{format:?}");
        assert!(
            !state
                .client_remote_refs
                .contains("refs/remotes/origin/other"),
            "{format:?}"
        );
    }
}

/// Deleting through a symbolic remote-tracking ref deletes the ref at the end of the chain and
/// writes the reflog lines of the symbolic refs as git does.
#[test]
fn deletions_through_symbolic_tracking_refs() {
    for format in Format::ALL {
        let cases: [(&str, Prepare); 4] = [
            ("one level", |f| {
                git::run(
                    &f.client,
                    &["symbolic-ref", "refs/remotes/origin/other", TRACKING],
                );
            }),
            ("two levels", |f| {
                git::run(
                    &f.client,
                    &["symbolic-ref", "refs/remotes/origin/s1", TRACKING],
                );
                git::run(
                    &f.client,
                    &[
                        "symbolic-ref",
                        "refs/remotes/origin/other",
                        "refs/remotes/origin/s1",
                    ],
                );
            }),
            ("dangling", |f| {
                git::run(
                    &f.client,
                    &[
                        "symbolic-ref",
                        "refs/remotes/origin/other",
                        "refs/remotes/origin/gone",
                    ],
                );
            }),
            ("cycle", |f| {
                git::run(
                    &f.client,
                    &[
                        "symbolic-ref",
                        "refs/remotes/origin/s1",
                        "refs/remotes/origin/other",
                    ],
                );
                git::run(
                    &f.client,
                    &[
                        "symbolic-ref",
                        "refs/remotes/origin/other",
                        "refs/remotes/origin/s1",
                    ],
                );
            }),
        ];
        for (name, prepare) in cases {
            let [(results, state), _] = compare_push(format, Fixture::new, &[], |f| {
                f.push_from_client_directly(&format!("{}:refs/heads/other", f.c1));
                git::run(&f.client, &["fetch", "--quiet", "origin"]);
                git::run(
                    &f.client,
                    &["update-ref", "-d", "refs/remotes/origin/other"],
                );
                prepare(f);
                PushRequest::new(
                    f.named(),
                    vec![UpdateSpec::delete("refs/heads/other", Expect::FastForward)],
                )
            });
            assert_eq!(results, [PushResult::Ok], "{format:?} {name}");
            assert!(
                !state.server_refs.contains("refs/heads/other"),
                "{format:?} {name}"
            );
        }
    }
}

#[test]
fn remote_refusals_of_deletions() {
    for format in Format::ALL {
        let cases: [(&str, &str, Prepare, &str); 2] = [
            (
                "deletions denied",
                "refs/heads/other",
                |f| run_ok(&f.srv, &["config", "receive.denyDeletes", "true"]),
                "deletion prohibited",
            ),
            (
                "current branch",
                MAIN,
                |_| {},
                "deletion of the current branch prohibited",
            ),
        ];
        for (name, remote_ref, prepare, reason) in cases {
            let [(results, state), _] = compare_push(format, Fixture::new, &[], |f| {
                remote_branches(f, &["refs/heads/other"]);
                prepare(f);
                PushRequest::new(
                    f.named(),
                    vec![UpdateSpec::delete(remote_ref, Expect::FastForward)],
                )
            });
            assert_eq!(
                results,
                [PushResult::Rejected(Rejection::Remote(reason.to_owned()))],
                "{format:?} {name}"
            );
            assert!(
                names_ref(&state.server_refs, remote_ref),
                "{format:?} {name}"
            );
        }
    }
}

/// Without `delete-refs`, deletions that pass the lease are rejected, and other updates are still
/// sent.
#[test]
fn remotes_without_deletions_reject_them() {
    for format in Format::ALL {
        let [(results, state), _] = compare_push(format, Fixture::new, &[], |f| {
            remote_branches(f, &["refs/heads/other", "refs/heads/other2"]);
            f.server.hide_capabilities(&["delete-refs"]);
            PushRequest::new(
                f.named(),
                vec![
                    UpdateSpec::delete("refs/heads/other", Expect::FastForward),
                    UpdateSpec::delete("refs/heads/other2", Expect::Exactly(f.c2.clone())),
                    UpdateSpec::new(&f.c2, MAIN, Expect::FastForward),
                ],
            )
        });
        assert_eq!(
            results,
            [
                PushResult::Rejected(Rejection::DeletesNotSupported),
                PushResult::Rejected(Rejection::Stale),
                PushResult::Ok,
            ],
            "{format:?}"
        );
        assert!(state.server_refs.contains("refs/heads/other"), "{format:?}");
    }
}

/// Updates of every kind in one push: only those passing the checks are sent, and only the
/// accepted and up-to-date ones move remote-tracking refs.
#[test]
fn several_updates_of_every_kind() {
    for format in Format::ALL {
        let [(results, state), _] = compare_push(format, Fixture::new, &[], |f| {
            f.push_from_client_directly(&format!("{}:refs/heads/same", f.c2));
            f.push_from_client_directly(&format!("{}:refs/heads/other", f.c2));
            remote_branches(f, &["refs/heads/gone"]);
            let sibling = sibling(f);
            PushRequest::new(
                f.named(),
                vec![
                    UpdateSpec::new(&f.c2, MAIN, Expect::FastForward),
                    UpdateSpec::new(&sibling, "refs/heads/other", Expect::FastForward),
                    UpdateSpec::new(&f.c2, "refs/heads/same", Expect::FastForward),
                    UpdateSpec::delete("refs/heads/gone", Expect::FastForward),
                    UpdateSpec::new(&sibling, "refs/heads/new", Expect::FastForward),
                ],
            )
        });
        assert_eq!(
            results,
            [
                PushResult::Ok,
                PushResult::Rejected(Rejection::NonFastForward),
                PushResult::UpToDate,
                PushResult::Ok,
                PushResult::Ok,
            ],
            "{format:?}"
        );
        assert_eq!(state.receive_pack_posts, 1, "{format:?}");
    }
}

#[test]
fn remote_refusals_among_several_updates() {
    for format in Format::ALL {
        let cases: [(&str, Prepare, [PushResult; 2]); 2] = [
            (
                "update hook refusing one ref",
                |f| {
                    set_server_hook(
                        f,
                        "update",
                        r#"test "$1" = refs/heads/other && exit 1; exit 0"#,
                    )
                },
                [
                    PushResult::Ok,
                    PushResult::Rejected(Rejection::Remote("hook declined".into())),
                ],
            ),
            (
                "pre-receive hook",
                |f| set_server_hook(f, "pre-receive", "exit 1"),
                [
                    PushResult::Rejected(Rejection::Remote("pre-receive hook declined".into())),
                    PushResult::Rejected(Rejection::Remote("pre-receive hook declined".into())),
                ],
            ),
        ];
        for (name, prepare, expected) in cases {
            let [(results, _), _] = compare_push(format, Fixture::new, &[], |f| {
                remote_branches(f, &["refs/heads/other"]);
                prepare(f);
                PushRequest::new(
                    f.named(),
                    vec![
                        UpdateSpec::new(&f.c2, MAIN, Expect::FastForward),
                        UpdateSpec::new(&f.c2, "refs/heads/other", Expect::FastForward),
                    ],
                )
            });
            assert_eq!(results, expected, "{format:?} {name}");
        }
    }
}

/// Commands are sent in git's order: advertised refs as advertised, then new refs as given. The
/// update hook runs per command, so its messages show the order.
#[test]
fn commands_are_sent_in_the_order_git_uses() {
    for format in Format::ALL {
        let [(_, state), _] = compare_push(format, Fixture::new, &[], |f| {
            remote_branches(f, &["refs/heads/other"]);
            set_server_hook(f, "update", r#"echo "update $1""#);
            PushRequest::new(
                f.named(),
                vec![
                    UpdateSpec::new(&f.c2, "refs/heads/zz", Expect::FastForward),
                    UpdateSpec::new(&f.c2, "refs/heads/aa", Expect::FastForward),
                    UpdateSpec::delete("refs/heads/other", Expect::FastForward),
                    UpdateSpec::new(&f.c2, MAIN, Expect::FastForward),
                ],
            )
        });
        assert_eq!(state.remote_messages.len(), 4, "{format:?}");
    }
}

/// Remote-tracking refs are written in the order of the commands, which decides the result.
#[test]
fn tracking_refs_are_written_in_command_order() {
    for format in Format::ALL {
        // The remote's `a/b` is deleted and `a` created: `origin/a/b` goes before `origin/a` is
        // written, so both succeed.
        let [(results, state), _] = compare_push(format, Fixture::new, &[], |f| {
            remote_branches(f, &["refs/heads/a/b"]);
            PushRequest::new(
                f.named(),
                vec![
                    UpdateSpec::new(&f.c2, "refs/heads/a", Expect::FastForward),
                    UpdateSpec::delete("refs/heads/a/b", Expect::FastForward),
                ],
            )
        });
        assert_eq!(results, [PushResult::Ok, PushResult::Ok], "{format:?}");
        assert!(
            names_ref(&state.client_remote_refs, "refs/remotes/origin/a"),
            "{format:?}: {state:?}"
        );

        // `origin/other` points to `origin/main`: `main` is updated, then deleting `other` deletes
        // `origin/main`.
        let masked = ["refs/remotes/origin/other"];
        let [(results, _), _] = compare_push(format, Fixture::new, &masked, |f| {
            remote_branches(f, &["refs/heads/other"]);
            git::run(
                &f.client,
                &["update-ref", "-d", "refs/remotes/origin/other"],
            );
            git::run(
                &f.client,
                &["symbolic-ref", "refs/remotes/origin/other", TRACKING],
            );
            PushRequest::new(
                f.named(),
                // Given in the opposite order: the advertisement order decides.
                vec![
                    UpdateSpec::delete("refs/heads/other", Expect::FastForward),
                    UpdateSpec::new(&f.c2, MAIN, Expect::FastForward),
                ],
            )
        });
        assert_eq!(results, [PushResult::Ok, PushResult::Ok], "{format:?}");
    }
}

/// An atomic push sends nothing once an update is rejected before sending.
#[test]
fn atomic_pushes_send_nothing_after_a_rejection() {
    for format in Format::ALL {
        let [(results, state), _] = compare_push(format, Fixture::new, &[], |f| {
            f.push_from_client_directly(&format!("{}:refs/heads/same", f.c2));
            f.push_from_client_directly(&format!("{}:refs/heads/other", f.c2));
            let sibling = sibling(f);
            let mut request = PushRequest::new(
                f.named(),
                vec![
                    UpdateSpec::new(&f.c2, MAIN, Expect::FastForward),
                    UpdateSpec::new(&sibling, "refs/heads/other", Expect::FastForward),
                    UpdateSpec::new(&f.c2, "refs/heads/same", Expect::FastForward),
                ],
            );
            request.atomic = true;
            request
        });
        assert_eq!(
            results,
            [
                PushResult::Rejected(Rejection::AtomicPushFailed),
                PushResult::Rejected(Rejection::NonFastForward),
                PushResult::UpToDate,
            ],
            "{format:?}"
        );
        assert_eq!(state.receive_pack_posts, 0, "{format:?}");
        // The up-to-date ref's remote-tracking ref is still created.
        assert!(
            names_ref(&state.client_remote_refs, "refs/remotes/origin/same"),
            "{format:?}: {state:?}"
        );
    }
}

#[test]
fn atomic_pushes_refused_by_the_remote() {
    for format in Format::ALL {
        let [(results, state), _] = compare_push(format, Fixture::new, &[], |f| {
            remote_branches(f, &["refs/heads/other"]);
            set_server_hook(
                f,
                "update",
                r#"test "$1" = refs/heads/other && exit 1; exit 0"#,
            );
            let mut request = PushRequest::new(
                f.named(),
                vec![
                    UpdateSpec::new(&f.c2, MAIN, Expect::FastForward),
                    UpdateSpec::new(&f.c2, "refs/heads/other", Expect::FastForward),
                ],
            );
            request.atomic = true;
            request
        });
        assert!(
            results
                .iter()
                .all(|result| matches!(result, PushResult::Rejected(Rejection::Remote(_)))),
            "{format:?}: {results:?}"
        );
        assert!(state.posts.iter().all(|post| post.atomic), "{format:?}");
        assert_eq!(
            state.tracking.as_deref(),
            Some(Fixture::new(format).c1.as_str())
        );
    }
}

/// Over HTTP, git reports no status for the other updates of an atomic push stopped by a
/// rejection it makes in send-pack (a deletion the remote does not accept, fetch first, needs
/// force), so only the resulting state is compared with git.
#[test]
fn atomic_pushes_stopped_where_git_reports_no_status() {
    type Setup = fn(&Fixture) -> UpdateSpec;
    let cases: [(&str, Setup, Rejection); 2] = [
        (
            "deletion the remote does not accept",
            |f| {
                remote_branches(f, &["refs/heads/other"]);
                f.server.hide_capabilities(&["delete-refs"]);
                UpdateSpec::delete("refs/heads/other", Expect::FastForward)
            },
            Rejection::DeletesNotSupported,
        ),
        (
            "fetch first",
            |f| {
                let elsewhere = move_elsewhere(f);
                run_ok(&f.srv, &["update-ref", "refs/heads/other", &elsewhere]);
                UpdateSpec::new(&f.c2, "refs/heads/other", Expect::FastForward)
            },
            Rejection::FetchFirst,
        ),
    ];
    for format in Format::ALL {
        for (name, setup, rejection) in cases.clone() {
            let drivers: [&dyn Driver; 2] = [&GitCli, &Gitperoxide];
            let [(_, git_state), (results, state)] = drivers.map(|driver| {
                let f = Fixture::new(format);
                let first = setup(&f);
                let mut request = PushRequest::new(
                    f.named(),
                    vec![
                        first,
                        UpdateSpec::new(&f.c2, "refs/heads/new", Expect::FastForward),
                    ],
                );
                request.atomic = true;
                let report = driver.push_all(&f.client, &request);
                let mut state = f.state();
                state.remote_messages = report.remote_messages.clone();
                (report.single(), state)
            });
            assert_eq!(git_state, state, "{format:?} {name}");
            assert_eq!(
                results,
                [
                    PushResult::Rejected(rejection),
                    PushResult::Rejected(Rejection::AtomicPushFailed),
                ],
                "{format:?} {name}"
            );
            assert_eq!(state.receive_pack_posts, 0, "{format:?} {name}");
        }
    }
}

/// Atomic pushes and push options fail as a whole on a remote that does not accept them where git
/// checks that. Like git over HTTP, a push of up-to-date updates only succeeds.
#[test]
fn unsupported_atomic_pushes_and_push_options_are_errors() {
    for format in Format::ALL {
        let cases: [(&str, bool, &[&str], bool); 4] = [
            ("atomic", true, &[], false),
            ("atomic, up to date", true, &[], true),
            ("push options", false, &["a"], false),
            ("push options, up to date", false, &["a"], true),
        ];
        for (name, atomic, options, up_to_date) in cases {
            let [(results, state), _] = compare_push(format, Fixture::new, &[], |f| {
                run_ok(&f.srv, &["config", "receive.advertiseAtomic", "false"]);
                let local = if up_to_date { &f.c1 } else { &f.c2 };
                let mut request = PushRequest::new(
                    f.named(),
                    vec![UpdateSpec::new(local, MAIN, Expect::FastForward)],
                );
                request.atomic = atomic;
                request.push_options = options.iter().map(|o| (*o).to_owned()).collect();
                request
            });
            if up_to_date {
                assert_eq!(results, [PushResult::UpToDate], "{format:?} {name}");
            } else {
                assert!(
                    matches!(results.as_slice(), [PushResult::Error(_)]),
                    "{format:?} {name}: {results:?}"
                );
            }
            assert_eq!(state.receive_pack_posts, 0, "{format:?} {name}");
        }

        // With neither accepted, atomic is reported.
        let fixture = Fixture::new(format);
        run_ok(
            &fixture.srv,
            &["config", "receive.advertiseAtomic", "false"],
        );
        let c2 = gix::ObjectId::from_hex(fixture.c2.as_bytes()).expect("valid id");
        let result = run_gitperoxide(
            &fixture.client,
            &fixture.named(),
            vec![push::Update {
                local: Some(c2),
                remote_ref: MAIN.try_into().expect("valid ref name"),
                expect: push::Expect::FastForward,
            }],
            |p| p.atomic(true).push_options(["a"]),
            &mut gix::progress::Discard,
        );
        assert!(
            matches!(
                error(&result),
                Some(push::Error::MissingCapability("atomic"))
            ),
            "{format:?}: {result:?}"
        );
    }
}

#[test]
fn push_options_reach_the_remote() {
    for format in Format::ALL {
        let mut cases: Vec<(&str, Vec<String>)> = vec![
            ("none", vec![]),
            ("several", vec!["a".into(), "b c".into(), String::new()]),
        ];
        // The git CLI takes push options as arguments, and Windows limits a command line to
        // 32767 characters.
        if !cfg!(windows) {
            cases.push(("longest", vec!["y".repeat(65516)]));
        }
        for (name, options) in cases {
            let [(results, state), _] = compare_push(format, Fixture::new, &[], |f| {
                run_ok(&f.srv, &["config", "receive.advertisePushOptions", "true"]);
                set_server_hook(
                    f,
                    "pre-receive",
                    r#"echo "count=${GIT_PUSH_OPTION_COUNT-unset}"
i=0
while [ "$i" -lt "${GIT_PUSH_OPTION_COUNT:-0}" ]; do
  eval "v=\$GIT_PUSH_OPTION_$i"
  if [ ${#v} -gt 100 ]; then echo "$i: ${#v} bytes"; else echo "$i: [$v]"; fi
  i=$((i + 1))
done"#,
                );
                let mut request = PushRequest::new(
                    f.named(),
                    vec![UpdateSpec::new(&f.c2, MAIN, Expect::FastForward)],
                );
                request.push_options = options.clone();
                request
            });
            assert_eq!(results, [PushResult::Ok], "{format:?} {name}");
            assert_eq!(
                state
                    .posts
                    .iter()
                    .map(|p| p.push_options)
                    .collect::<Vec<_>>(),
                [!options.is_empty()],
                "{format:?} {name}"
            );
            assert_eq!(
                state.remote_messages.first().map(String::as_str),
                Some(format!("count={}", options.len()).as_str()),
                "{format:?} {name}"
            );
        }
    }
}

#[test]
fn push_options_are_not_needed_by_remotes_without_them() {
    for format in Format::ALL {
        let [(results, _), _] = compare_push(format, Fixture::new, &[], |f| {
            PushRequest::new(
                f.named(),
                vec![UpdateSpec::new(&f.c2, MAIN, Expect::FastForward)],
            )
        });
        assert_eq!(results, [PushResult::Ok], "{format:?}");
    }
}

/// Run the push `setup` returns with `driver` alone, from a fresh fixture made by `fixture`.
fn push_alone(
    driver: &dyn Driver,
    format: Format,
    fixture: fn(Format) -> Fixture,
    setup: impl Fn(&Fixture) -> PushRequest,
) -> (Vec<PushResult>, State) {
    let fixture = fixture(format);
    let request = setup(&fixture);
    let report = driver.push_all(&fixture.client, &request);
    (report.single(), fixture.state())
}

/// Run the push `setup` returns with gitperoxide alone, from a fresh fixture, and return its
/// result: unlike the driver's, it tells why a push to one URL failed where every update has a
/// status.
fn gitperoxide_result(
    format: Format,
    setup: impl Fn(&Fixture) -> PushRequest,
) -> Result<push::Outcome, push::Failure> {
    let fixture = Fixture::new(format);
    let request = setup(&fixture);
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
            expect: match &update.expect {
                Expect::FastForward => push::Expect::FastForward,
                Expect::Absent => push::Expect::Absent,
                Expect::Force => push::Expect::Force,
                Expect::Exactly(old) => push::Expect::Exactly(id(old)),
            },
        })
        .collect();
    run_gitperoxide(
        &fixture.client,
        &request.remote,
        updates,
        |p| {
            p.atomic(request.atomic)
                .push_options(request.push_options.iter().map(String::as_str))
        },
        &mut gix::progress::Discard,
    )
}

/// Why the push of [`gitperoxide_result`] failed, as text, if it did.
fn gitperoxide_error(format: Format, setup: impl Fn(&Fixture) -> PushRequest) -> Option<String> {
    gitperoxide_result(format, setup)
        .err()
        .map(|failure| format!("{:?}", failure.error))
}

/// Push `c2` to `main` with gitperoxide after `prepare`, with `configure` adjusting the push.
fn push_c2(
    format: Format,
    prepare: impl Fn(&Fixture),
    configure: impl FnOnce(push::Prepare<'_>) -> push::Prepare<'_>,
) -> (Result<push::Outcome, push::Failure>, State, State) {
    let fixture = Fixture::new(format);
    prepare(&fixture);
    let before = fixture.state();
    let c2 = gix::ObjectId::from_hex(fixture.c2.as_bytes()).expect("valid id");
    let result = run_gitperoxide(
        &fixture.client,
        &fixture.named(),
        vec![push::Update {
            local: Some(c2),
            remote_ref: MAIN.try_into().expect("valid ref name"),
            expect: push::Expect::FastForward,
        }],
        configure,
        &mut gix::progress::Discard,
    );
    (result, before, fixture.state())
}

/// Write a hook of the client that records that it ran in `ran` next to the client.
fn write_client_hook(f: &Fixture, name: &str) -> PathBuf {
    let ran = f.client.parent().expect("has parent").join("ran");
    let hook = f.client.join(".git/hooks").join(name);
    std::fs::create_dir_all(hook.parent().expect("has parent")).expect("create hooks directory");
    let script = format!("#!/bin/sh\necho ran >> '{}'\n", git::shell_path(&ran));
    std::fs::write(&hook, script).expect("write hook");
    make_executable(&hook);
    ran
}

/// git runs a `reference-transaction` hook when it writes remote-tracking refs, after the remote
/// changed. gitperoxide refuses before connecting, unless hooks are skipped, and does not refuse a
/// push that writes no remote-tracking ref.
#[test]
fn reference_transaction_hooks_are_refused_unless_skipped() {
    for format in Format::ALL {
        let (result, before, after) = push_c2(
            format,
            |f| {
                write_client_hook(f, "reference-transaction");
            },
            |p| p,
        );
        assert!(
            matches!(error(&result), Some(push::Error::Unsupported(_))),
            "{format:?}: {result:?}"
        );
        assert_eq!(after, before, "{format:?}");

        let fixture = Fixture::new(format);
        let ran = write_client_hook(&fixture, "reference-transaction");
        let c2 = gix::ObjectId::from_hex(fixture.c2.as_bytes()).expect("valid id");
        let result = run_gitperoxide(
            &fixture.client,
            &fixture.named(),
            vec![push::Update {
                local: Some(c2),
                remote_ref: MAIN.try_into().expect("valid ref name"),
                expect: push::Expect::FastForward,
            }],
            |p| p.skip_hooks(true),
            &mut gix::progress::Discard,
        );
        assert!(result.is_ok(), "{format:?}: {result:?}");
        assert_eq!(
            fixture.state().tracking.as_deref(),
            Some(fixture.c2.as_str())
        );
        assert!(!ran.exists(), "{format:?}: the hook ran");

        // With two remotes of the URL, a push to it writes no remote-tracking ref, and git runs
        // no hook.
        let [(results, _), _] = compare_push(format, Fixture::new, &[], |f| {
            write_client_hook(f, "reference-transaction");
            let url = f.server.url("srv.git");
            git::run(&f.client, &["remote", "add", "other", &url]);
            PushRequest::new(
                f.url(),
                vec![UpdateSpec::new(&f.c2, MAIN, Expect::FastForward)],
            )
        });
        assert_eq!(results, [PushResult::Ok], "{format:?}");
    }
}

/// Signing settings that git rejects or that the remote cannot honour fail as in git, and a push
/// that git would sign is refused.
#[test]
fn signed_pushes() {
    let set = |f: &Fixture, value: &str| git::run(&f.client, &["config", "push.gpgSign", value]);
    let ask_for_signatures = |f: &Fixture| {
        git::run(&f.srv, &["config", "receive.certNonceSeed", "seed"]);
    };
    // A program that git would run to sign. It fails, so a push git signs fails.
    let stub_gpg = |f: &Fixture| {
        let program = f.client.parent().expect("has parent").join("gpg-stub");
        std::fs::write(&program, "#!/bin/sh\nexit 1\n").expect("write program");
        make_executable(&program);
        git::run(&f.client, &["config", "gpg.program", path(&program)]);
    };
    for format in Format::ALL {
        let c2_to_main = |f: &Fixture| {
            PushRequest::new(
                f.named(),
                vec![UpdateSpec::new(&f.c2, MAIN, Expect::FastForward)],
            )
        };
        // Values git does not read, and `true` without a remote that asks for signatures, fail
        // before anything is sent.
        for value in ["bogus", "true"] {
            let [(results, state), _] = compare_push(format, Fixture::new, &[], |f| {
                set(f, value);
                c2_to_main(f)
            });
            assert!(
                matches!(results.as_slice(), [PushResult::Error(_)]),
                "{format:?} {value}: {results:?}"
            );
            assert_eq!(state.receive_pack_posts, 0, "{format:?} {value}");
        }
        // `if-asked` pushes unsigned to a remote that does not ask.
        let [(results, _), _] = compare_push(format, Fixture::new, &[], |f| {
            set(f, "if-asked");
            c2_to_main(f)
        });
        assert_eq!(results, [PushResult::Ok], "{format:?}");
        // With nothing past the up-to-date updates, git checks nothing.
        let up_to_date = |f: &Fixture| {
            set(f, "true");
            PushRequest::new(
                f.named(),
                vec![UpdateSpec::new(&f.c1, MAIN, Expect::FastForward)],
            )
        };
        let [(results, _), _] = compare_push(format, Fixture::new, &[], up_to_date);
        assert_eq!(results, [PushResult::UpToDate], "{format:?}");
        assert_eq!(gitperoxide_error(format, up_to_date), None, "{format:?}");

        // An update rejected as fetch first reaches the check, where git fails after it reported
        // the rejection.
        let fetch_first = |f: &Fixture| {
            set(f, "true");
            move_elsewhere(f);
            c2_to_main(f)
        };
        let [(results, _), _] = compare_push(format, Fixture::new, &[], fetch_first);
        assert_eq!(
            results,
            [PushResult::Rejected(Rejection::FetchFirst)],
            "{format:?}"
        );
        let fixture = Fixture::new(format);
        fetch_first(&fixture);
        let c2 = gix::ObjectId::from_hex(fixture.c2.as_bytes()).expect("valid id");
        let result = run_gitperoxide(
            &fixture.client,
            &fixture.named(),
            vec![push::Update {
                local: Some(c2),
                remote_ref: MAIN.try_into().expect("valid ref name"),
                expect: push::Expect::FastForward,
            }],
            |p| p,
            &mut gix::progress::Discard,
        );
        assert!(
            matches!(
                error(&result),
                Some(push::Error::MissingCapability("push-cert"))
            ),
            "{format:?}: {result:?}"
        );

        // A remote that asks for signatures: git would run a program to sign what it sends.
        for value in ["true", "if-asked"] {
            let (result, before, after) = push_c2(
                format,
                |f| {
                    set(f, value);
                    ask_for_signatures(f);
                },
                |p| p,
            );
            assert!(
                matches!(error(&result), Some(push::Error::Unsupported(_))),
                "{format:?} {value}: {result:?}"
            );
            assert_eq!(after.server_refs, before.server_refs, "{format:?} {value}");
            assert_eq!(after.receive_pack_posts, 0, "{format:?} {value}");
        }
        // With nothing to send, git signs nothing, so the push goes on as in git.
        let nothing_to_sign = |f: &Fixture| {
            set(f, "true");
            ask_for_signatures(f);
            stub_gpg(f);
            move_elsewhere(f);
            c2_to_main(f)
        };
        assert_eq!(
            gitperoxide_error(format, nothing_to_sign),
            None,
            "{format:?}"
        );
        let [(results, state), _] = compare_push(format, Fixture::new, &[], nothing_to_sign);
        assert_eq!(
            results,
            [PushResult::Rejected(Rejection::FetchFirst)],
            "{format:?}"
        );
        assert_eq!(state.receive_pack_posts, 0, "{format:?}");
        // An atomic push with a rejected update sends nothing either. git reports no status for
        // the other update there, so only the states are compared.
        let atomic = |f: &Fixture| {
            remote_branches(f, &["refs/heads/other"]);
            move_elsewhere(f);
            set(f, "true");
            ask_for_signatures(f);
            stub_gpg(f);
            let mut request = PushRequest::new(
                f.named(),
                vec![
                    UpdateSpec::new(&f.c2, MAIN, Expect::FastForward),
                    UpdateSpec::new(&f.c2, "refs/heads/other", Expect::FastForward),
                ],
            );
            request.atomic = true;
            request
        };
        assert_eq!(gitperoxide_error(format, atomic), None, "{format:?}");
        let (_, git_state) = push_alone(&GitCli, format, Fixture::new, atomic);
        let (results, state) = push_alone(&Gitperoxide, format, Fixture::new, atomic);
        assert_eq!(state, git_state, "{format:?}");
        assert_eq!(
            results,
            [
                PushResult::Rejected(Rejection::FetchFirst),
                PushResult::Rejected(Rejection::AtomicPushFailed),
            ],
            "{format:?}"
        );
        // Push options the remote does not accept are reported before the signature, as in git.
        let fixture = Fixture::new(format);
        set(&fixture, "true");
        ask_for_signatures(&fixture);
        fixture.server.hide_capabilities(&["push-options"]);
        let c2 = gix::ObjectId::from_hex(fixture.c2.as_bytes()).expect("valid id");
        let result = run_gitperoxide(
            &fixture.client,
            &fixture.named(),
            vec![push::Update {
                local: Some(c2),
                remote_ref: MAIN.try_into().expect("valid ref name"),
                expect: push::Expect::FastForward,
            }],
            |p| p.push_options(["a"]),
            &mut gix::progress::Discard,
        );
        assert!(
            matches!(
                error(&result),
                Some(push::Error::MissingCapability("push-options"))
            ),
            "{format:?}: {result:?}"
        );
    }
}

/// An atomic push stops before checking capabilities if an update is rejected as not
/// fast-forward, also with an update rejected as fetch first.
#[test]
fn atomic_pushes_stopped_early_check_no_capabilities() {
    for format in Format::ALL {
        let stopped = |f: &Fixture| {
            run_ok(&f.srv, &["config", "receive.advertiseAtomic", "false"]);
            remote_branches(f, &["refs/heads/diverged", "refs/heads/other"]);
            let sibling = sibling(f);
            f.push_from_client_directly(&format!("{sibling}:refs/heads/diverged"));
            git::run(&f.client, &["fetch", "--quiet", "origin"]);
            move_elsewhere(f);
            let mut request = PushRequest::new(
                f.named(),
                vec![
                    UpdateSpec::new(&f.c2, MAIN, Expect::FastForward),
                    UpdateSpec::new(&f.c2, "refs/heads/diverged", Expect::FastForward),
                    UpdateSpec::new(&f.c2, "refs/heads/other", Expect::FastForward),
                ],
            );
            request.atomic = true;
            request
        };
        let [(results, state), _] = compare_push(format, Fixture::new, &[], stopped);
        assert!(
            !results
                .iter()
                .any(|result| matches!(result, PushResult::Error(_))),
            "{format:?}: {results:?}"
        );
        assert_eq!(state.receive_pack_posts, 0, "{format:?}");
        assert_eq!(gitperoxide_error(format, stopped), None, "{format:?}");
    }
}

/// An update rejected as fetch first reaches the point where git checks the capabilities, also
/// without anything to send: an atomic push or push options fail there as in git.
#[test]
fn fetch_first_reaches_the_capability_checks() {
    type Adjust = fn(&Fixture, &mut PushRequest);
    for format in Format::ALL {
        let cases: [(&str, Adjust, &str); 2] = [
            (
                "atomic",
                |f, request| {
                    run_ok(&f.srv, &["config", "receive.advertiseAtomic", "false"]);
                    request.atomic = true;
                },
                "MissingCapability(\"atomic\")",
            ),
            (
                "push options",
                |f, request| {
                    f.server.hide_capabilities(&["push-options"]);
                    request.push_options = vec!["a".into()];
                },
                "MissingCapability(\"push-options\")",
            ),
        ];
        for (name, adjust, expected) in cases {
            let setup = |f: &Fixture| {
                move_elsewhere(f);
                let mut request = PushRequest::new(
                    f.named(),
                    vec![UpdateSpec::new(&f.c2, MAIN, Expect::FastForward)],
                );
                adjust(f, &mut request);
                request
            };
            let [(results, state), _] = compare_push(format, Fixture::new, &[], setup);
            assert_eq!(
                results,
                [PushResult::Rejected(Rejection::FetchFirst)],
                "{format:?} {name}"
            );
            assert_eq!(state.receive_pack_posts, 0, "{format:?} {name}");
            assert_eq!(
                gitperoxide_error(format, setup).as_deref(),
                Some(expected),
                "{format:?} {name}"
            );
        }
    }
}

/// Without push options given, those of `push.pushOption` are sent, as git sends them.
#[test]
fn configured_push_options() {
    for format in Format::ALL {
        let configured = |f: &Fixture| {
            run_ok(&f.srv, &["config", "receive.advertisePushOptions", "true"]);
            for value in ["a", "", "b", "c"] {
                git::run(&f.client, &["config", "--add", "push.pushOption", value]);
            }
        };
        let [(results, state), _] = compare_push(format, Fixture::new, &[], |f| {
            configured(f);
            PushRequest::new(
                f.named(),
                vec![UpdateSpec::new(&f.c2, MAIN, Expect::FastForward)],
            )
        });
        assert_eq!(results, [PushResult::Ok], "{format:?}");
        assert_eq!(state.posts[0].options, ["b", "c"], "{format:?}");

        // Options given replace them.
        let [(results, state), _] = compare_push(format, Fixture::new, &[], |f| {
            configured(f);
            let mut request = PushRequest::new(
                f.named(),
                vec![UpdateSpec::new(&f.c2, MAIN, Expect::FastForward)],
            );
            request.push_options = vec!["x".into()];
            request
        });
        assert_eq!(results, [PushResult::Ok], "{format:?}");
        assert_eq!(state.posts[0].options, ["x"], "{format:?}");

        // Values that cannot be sent are errors of the configuration before connecting.
        let long = "x".repeat(65517);
        for value in ["\"a\\nb\"", long.as_str()] {
            let error = gitperoxide_error(format, |f| {
                run_ok(&f.srv, &["config", "receive.advertisePushOptions", "true"]);
                let config = f.client.join(".git/config");
                let mut text = std::fs::read_to_string(&config).expect("read config");
                text.push_str(&format!("[push]\n\tpushOption = {value}\n"));
                std::fs::write(&config, text).expect("write config");
                PushRequest::new(
                    f.named(),
                    vec![UpdateSpec::new(&f.c2, MAIN, Expect::FastForward)],
                )
            });
            assert!(
                error
                    .as_deref()
                    .is_some_and(|error| error.starts_with("Configure")),
                "{format:?}: {error:?}"
            );
        }

        // A key without a value is an error before connecting.
        let [(results, state), _] = compare_push(format, Fixture::new, &[], |f| {
            run_ok(&f.srv, &["config", "receive.advertisePushOptions", "true"]);
            let config = f.client.join(".git/config");
            let mut text = std::fs::read_to_string(&config).expect("read config");
            text.push_str("[push]\n\tpushOption\n");
            std::fs::write(&config, text).expect("write config");
            PushRequest::new(
                f.named(),
                vec![UpdateSpec::new(&f.c2, MAIN, Expect::FastForward)],
            )
        });
        assert!(
            matches!(results.as_slice(), [PushResult::Error(_)]),
            "{format:?}: {results:?}"
        );
        assert_eq!(state.receive_pack_posts, 0, "{format:?}");
    }
}

/// Like git, a push appends to an existing reflog of a remote-tracking ref also when
/// `core.logAllRefUpdates` is false.
#[test]
fn existing_tracking_reflogs_are_appended_to_without_log_all_ref_updates() {
    for format in Format::ALL {
        let [(result, state), _] = compare(format, |f| {
            git::run(&f.client, &["config", "core.logAllRefUpdates", "false"]);
            (f.named(), f.c2.clone())
        });
        assert_eq!(result, PushResult::Ok, "{format:?}");
        assert_eq!(state.tracking_reflog.as_deref(), Some("update by push"));
    }
}

/// Identities that git writes after changing them are refused before connecting, as fetch
/// refuses them, and no partial reflog line is left.
#[test]
fn identities_git_changes_are_refused_before_connecting() {
    for format in Format::ALL {
        for (key, value) in [("user.name", ""), ("user.email", "<x@example.com>")] {
            let (result, before, after) = push_c2(
                format,
                |f| {
                    git::run(&f.client, &["config", key, value]);
                },
                |p| p,
            );
            assert!(
                matches!(error(&result), Some(push::Error::Unsupported(_))),
                "{format:?} {key}: {result:?}"
            );
            assert_eq!(after, before, "{format:?} {key}");
        }
    }
}

/// A repository shared with a group has its refs written with other permissions, which
/// gitperoxide does not set: a push that writes remote-tracking refs is refused.
#[test]
fn shared_repositories_are_refused_where_tracking_refs_are_written() {
    for format in Format::ALL {
        let (result, before, after) = push_c2(
            format,
            |f| {
                git::run(&f.client, &["config", "core.sharedRepository", "group"]);
            },
            |p| p,
        );
        assert!(
            matches!(error(&result), Some(push::Error::Unsupported(_))),
            "{format:?}: {result:?}"
        );
        assert_eq!(after, before, "{format:?}");

        let [(results, _), _] = compare_push(format, Fixture::new, &[], |f| {
            git::run(&f.client, &["config", "core.sharedRepository", "group"]);
            let url = f.server.url("srv.git");
            git::run(&f.client, &["remote", "add", "other", &url]);
            PushRequest::new(
                f.url(),
                vec![UpdateSpec::new(&f.c2, MAIN, Expect::FastForward)],
            )
        });
        assert_eq!(results, [PushResult::Ok], "{format:?}");
    }
}

/// `HEAD` that points to a remote-tracking ref gets the reflog lines git writes.
#[test]
fn head_pointing_to_a_tracking_ref_gets_reflog_lines() {
    for format in Format::ALL {
        // A changed value, the same value, and a deletion.
        const OTHER: &str = "refs/heads/other";
        type Update = fn(&Fixture) -> UpdateSpec;
        let cases: [(&str, Update, PushResult); 3] = [
            (
                "update",
                |f| UpdateSpec::new(&f.c2, OTHER, Expect::FastForward),
                PushResult::Ok,
            ),
            (
                "same value",
                |f| UpdateSpec::new(&f.c1, OTHER, Expect::FastForward),
                PushResult::UpToDate,
            ),
            (
                "deletion",
                |_| UpdateSpec::delete(OTHER, Expect::FastForward),
                PushResult::Ok,
            ),
        ];
        for (name, update, expected) in cases {
            let [(results, state), _] = compare_push(format, Fixture::new, &[], |f| {
                remote_branches(f, &[OTHER]);
                git::run(
                    &f.client,
                    &["symbolic-ref", "HEAD", "refs/remotes/origin/other"],
                );
                PushRequest::new(f.named(), vec![update(f)])
            });
            assert_eq!(results, [expected], "{format:?} {name}");
            let last = state.head_reflog.last().expect("a line");
            assert!(
                last.message == "update by push" || last.message.is_empty(),
                "{format:?} {name}: {last:?}"
            );
        }

        // Where git writes no line or a zero previous value, gitperoxide writes the line with
        // the previous value. `alias` is a symbolic remote-tracking ref to `main`'s, and `HEAD`
        // points to it. (pushed ref, new value, expected line of `HEAD`)
        const ALIAS: &str = "refs/remotes/origin/alias";
        let fixture = Fixture::new(format);
        let (c1, c2) = (fixture.c1.clone(), fixture.c2.clone());
        let null = null_hex(format);
        let cases = [
            (MAIN, Some(&c2), (&c1, &c2, "update by push")),
            (MAIN, Some(&c1), (&c1, &c1, "update by push")),
            // The remote refuses to delete its current branch, so another one is deleted.
            ("refs/heads/other", None, (&c1, &null, "")),
            ("refs/heads/alias", Some(&c2), (&c1, &c2, "update by push")),
            ("refs/heads/alias", None, (&c1, &null, "")),
        ];
        for (pushed, new, expected) in cases {
            let fixture = Fixture::new(format);
            let tracking = if pushed == "refs/heads/other" {
                remote_branches(&fixture, &[pushed]);
                "refs/remotes/origin/other"
            } else {
                TRACKING
            };
            git::run(&fixture.client, &["symbolic-ref", ALIAS, tracking]);
            git::run(&fixture.client, &["symbolic-ref", "HEAD", ALIAS]);
            if pushed == "refs/heads/alias" {
                fixture.push_from_client_directly(&format!("{}:{pushed}", fixture.c1));
            }
            let update = match new {
                Some(new) => UpdateSpec::new(new, pushed, Expect::Force),
                None => UpdateSpec::delete(pushed, Expect::Force),
            };
            let request = PushRequest::new(fixture.named(), vec![update]);
            let results = Gitperoxide.push_all(&fixture.client, &request).single();
            let case = format!("{format:?} {pushed} {new:?}");
            assert!(
                !results
                    .iter()
                    .any(|result| matches!(result, PushResult::Error(_))),
                "{case}: {results:?}"
            );
            let state = fixture.state();
            let last = state.head_reflog.last().expect("a line");
            assert_eq!(
                (
                    last.previous.as_str(),
                    last.new.as_str(),
                    last.message.as_str()
                ),
                (expected.0.as_str(), expected.1.as_str(), expected.2),
                "{case}"
            );
        }
    }
}

/// Make the client shallow at `commits`, written in this order.
fn make_shallow(f: &Fixture, commits: &[&str]) {
    let text: String = commits.iter().map(|id| format!("{id}\n")).collect();
    std::fs::write(f.client.join(".git/shallow"), text).expect("write shallow");
}

/// Like git, a shallow repository sends its boundary before the commands, sorted and without
/// repetitions, so that the remote can tell whether it has the history left out.
#[test]
fn shallow_repositories_send_their_boundary() {
    for format in Format::ALL {
        // The remote has the history past the boundary.
        let [(results, state), _] = compare_push(format, Fixture::new, &[], |f| {
            let sibling = sibling(f);
            make_shallow(f, &[&sibling, &f.c1, &sibling]);
            PushRequest::new(
                f.named(),
                vec![UpdateSpec::new(&f.c2, MAIN, Expect::FastForward)],
            )
        });
        assert_eq!(results, [PushResult::Ok], "{format:?}");
        assert_eq!(state.posts[0].shallow.len(), 2, "{format:?}: {state:?}");

        // History past the boundary does not count for the fast-forward check.
        let [(results, _), _] = compare_push(format, Fixture::new, &[], |f| {
            make_shallow(f, &[&f.c2]);
            PushRequest::new(
                f.named(),
                vec![UpdateSpec::new(&f.c2, MAIN, Expect::FastForward)],
            )
        });
        assert_eq!(
            results,
            [PushResult::Rejected(Rejection::NonFastForward)],
            "{format:?}"
        );

        // A deletion alone sends it too.
        let [(results, state), _] = compare_push(format, Fixture::new, &[], |f| {
            remote_branches(f, &["refs/heads/other"]);
            make_shallow(f, &[&f.c1]);
            PushRequest::new(
                f.named(),
                vec![UpdateSpec::delete("refs/heads/other", Expect::FastForward)],
            )
        });
        assert_eq!(results, [PushResult::Ok], "{format:?}");
        assert_eq!(state.posts[0].shallow.len(), 1, "{format:?}: {state:?}");

        // The remote lacks the history past the boundary: it refuses, or takes the boundary.
        for (allowed, expected_ok) in [("false", false), ("true", true)] {
            let [(results, _), _] = compare_push(format, Fixture::with_empty_server, &[], |f| {
                run_ok(&f.srv, &["config", "receive.shallowUpdate", allowed]);
                make_shallow(f, &[&f.c2]);
                PushRequest::new(
                    f.named(),
                    vec![UpdateSpec::new(&f.c2, MAIN, Expect::FastForward)],
                )
            });
            assert_eq!(
                results == [PushResult::Ok],
                expected_ok,
                "{format:?} {allowed}: {results:?}"
            );
        }
    }
}

/// Like git, the lines that an unchanged remote-tracking ref gives its symbolic refs and `HEAD`
/// are written under the ref's lock: where another holds it, none is written and the failure is
/// reported on the update.
#[test]
fn unchanged_tracking_refs_are_locked_for_their_reflog_lines() {
    const ALIAS: &str = "refs/remotes/origin/alias";
    for format in Format::ALL {
        // `HEAD`, which gets the line, is locked too, as in git; so is the ref, whose value is
        // read again under its lock. `HEAD` points to the remote-tracking ref, or to it through
        // `alias`, which gets no line.
        let cases = [
            (TRACKING, "refs/remotes/origin/main.lock"),
            (TRACKING, "HEAD.lock"),
            (ALIAS, "refs/remotes/origin/main.lock"),
            (ALIAS, "HEAD.lock"),
        ];
        for (head, lock) in cases {
            let setup = |f: &Fixture| {
                git::run(&f.client, &["symbolic-ref", ALIAS, TRACKING]);
                git::run(&f.client, &["symbolic-ref", "HEAD", head]);
                std::fs::write(f.client.join(".git").join(lock), "").expect("write lock");
                PushRequest::new(
                    f.named(),
                    vec![UpdateSpec::new(&f.c1, MAIN, Expect::FastForward)],
                )
            };
            let [_, (results, state)] = compare_push(format, Fixture::new, &[], setup);
            assert_eq!(results, [PushResult::UpToDate], "{format:?} {head} {lock}");
            assert!(
                !state
                    .head_reflog
                    .iter()
                    .any(|line| line.message == "update by push"),
                "{format:?} {head} {lock}: {state:?}"
            );
            let outcome = gitperoxide_result(format, setup).expect("the push succeeds");
            let update = &outcome.destinations[0].updates[0];
            assert!(
                update.tracking_ref_error.is_some(),
                "{format:?} {head} {lock}: {update:?}"
            );
        }

        // A remote-tracking ref that is itself symbolic gets the line, and is locked for it.
        let setup = |f: &Fixture| {
            remote_branches(f, &["refs/heads/s1"]);
            git::run(
                &f.client,
                &["symbolic-ref", "refs/remotes/origin/s1", TRACKING],
            );
            std::fs::write(f.client.join(".git/refs/remotes/origin/s1.lock"), "")
                .expect("write lock");
            PushRequest::new(
                f.named(),
                vec![UpdateSpec::new(&f.c1, "refs/heads/s1", Expect::FastForward)],
            )
        };
        let [(results, _), _] = compare_push(format, Fixture::new, &[], setup);
        assert_eq!(results, [PushResult::UpToDate], "{format:?}");
        let outcome = gitperoxide_result(format, setup).expect("the push succeeds");
        let update = &outcome.destinations[0].updates[0];
        assert!(
            update.tracking_ref_error.is_some(),
            "{format:?}: {update:?}"
        );

        // A negative timeout waits as long as it takes; with no other holder, the lines are
        // written at once.
        let outcome = gitperoxide_result(format, |f| {
            git::run(&f.client, &["config", "core.filesRefLockTimeout", "-1"]);
            git::run(&f.client, &["symbolic-ref", ALIAS, TRACKING]);
            git::run(&f.client, &["symbolic-ref", "HEAD", ALIAS]);
            PushRequest::new(
                f.named(),
                vec![UpdateSpec::new(&f.c1, MAIN, Expect::FastForward)],
            )
        })
        .expect("the push succeeds");
        let update = &outcome.destinations[0].updates[0];
        assert!(
            update.tracking_ref_error.is_none(),
            "{format:?}: {update:?}"
        );
    }
}

/// A deletion of a remote-tracking ref locks the refs that get a line, the symbolic refs and
/// `HEAD`, as git does: where another holds one of them, nothing changes.
#[test]
fn deleted_tracking_refs_are_locked_for_their_reflog_lines() {
    const OTHER: &str = "refs/remotes/origin/other";
    for format in Format::ALL {
        // (the remote branch deleted, a symbolic ref to `other` or none, what `HEAD` points to, the
        // lock held)
        let cases = [
            ("refs/heads/other", None, OTHER, "HEAD.lock"),
            (
                "refs/heads/s1",
                Some("refs/remotes/origin/s1"),
                TRACKING,
                "refs/remotes/origin/s1.lock",
            ),
        ];
        for (deleted, symbolic, head, lock) in cases {
            let setup = |f: &Fixture| {
                remote_branches(f, &["refs/heads/other", "refs/heads/s1"]);
                if let Some(symbolic) = symbolic {
                    git::run(&f.client, &["symbolic-ref", symbolic, OTHER]);
                }
                git::run(&f.client, &["symbolic-ref", "HEAD", head]);
                std::fs::write(f.client.join(".git").join(lock), "").expect("write lock");
                PushRequest::new(f.named(), vec![UpdateSpec::delete(deleted, Expect::Force)])
            };
            let [(results, state), _] = compare_push(format, Fixture::new, &[], setup);
            assert_eq!(results, [PushResult::Ok], "{format:?} {lock}");
            assert!(
                state.client_remote_refs.contains(OTHER),
                "{format:?} {lock}: {state:?}"
            );
        }
    }
}

/// Directories made for a lock are removed after it, but never `refs/remotes`, as in git.
#[test]
fn locks_leave_the_directories_of_refs_in_place() {
    for format in Format::ALL {
        for driver in [&GitCli as &dyn Driver, &Gitperoxide] {
            let fixture = Fixture::new(format);
            // Only packed refs, and only the remote-tracking refs below `refs/remotes`.
            git::run(
                &fixture.client,
                &["remote", "set-head", "origin", "--delete"],
            );
            git::run(&fixture.client, &["symbolic-ref", "HEAD", TRACKING]);
            git::run(&fixture.client, &["pack-refs", "--all"]);
            assert!(
                !fixture.client.join(".git/refs/remotes/origin").exists(),
                "{format:?}: no loose remote-tracking refs"
            );
            let remotes = fixture.client.join(".git/refs/remotes");
            let request = PushRequest::new(
                fixture.named(),
                vec![UpdateSpec::new(&fixture.c1, MAIN, Expect::FastForward)],
            );
            let results = driver.push_all(&fixture.client, &request).single();
            assert_eq!(results, [PushResult::UpToDate], "{format:?}");
            assert!(remotes.is_dir(), "{format:?} {}", driver.name());
            assert!(fixture.client.join(".git/refs").is_dir(), "{format:?}");
        }
    }
}

/// A remote-tracking ref directly below `refs/` leaves `refs/` in place too, as in git.
#[test]
fn locks_leave_refs_in_place_for_refs_directly_below_it() {
    for format in Format::ALL {
        for driver in [&GitCli as &dyn Driver, &Gitperoxide] {
            let fixture = Fixture::new(format);
            git::run(
                &fixture.client,
                &["config", "remote.origin.fetch", "+refs/heads/*:refs/*"],
            );
            git::run(&fixture.client, &["fetch", "--quiet", "origin"]);
            git::run(&fixture.client, &["symbolic-ref", "HEAD", "refs/main"]);
            git::run(
                &fixture.client,
                &["remote", "set-head", "origin", "--delete"],
            );
            git::run(&fixture.client, &["update-ref", "-d", TRACKING]);
            git::run(&fixture.client, &["pack-refs", "--all"]);
            // Nothing is left below `refs/` but empty directories, which git does not need.
            let refs = fixture.client.join(".git/refs");
            for entry in std::fs::read_dir(&refs).expect("read refs") {
                std::fs::remove_dir(entry.expect("entry").path()).expect("an empty directory");
            }
            let request = PushRequest::new(
                fixture.named(),
                vec![UpdateSpec::new(&fixture.c1, MAIN, Expect::FastForward)],
            );
            let results = driver.push_all(&fixture.client, &request).single();
            assert_eq!(results, [PushResult::UpToDate], "{format:?}");
            assert!(
                fixture.client.join(".git/refs").is_dir(),
                "{format:?} {}",
                driver.name()
            );
        }
    }
}

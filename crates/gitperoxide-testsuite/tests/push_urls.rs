//! Scenarios of where a push goes: the push URLs of remotes, pushes to a URL, the remote-tracking
//! refs that follow, and what happens when the push to one of several URLs fails.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use gitperoxide::gix;
use gitperoxide::push;
use gitperoxide_testsuite::driver::{
    Driver, Expect, GitCli, Gitperoxide, PushRequest, PushResult, Rejection, Remote, UpdateSpec,
    run_gitperoxide,
};
use gitperoxide_testsuite::git::{self, Format, ReflogLine, remote_reflogs};
use gitperoxide_testsuite::server::{Redirect, Server};

const MAIN: &str = "refs/heads/main";
const NEW: &str = "refs/heads/new";

/// The usual `origin`, which pushes to `srv.git`.
const ORIGIN: &str = "[remote \"origin\"]\nurl = {base}/srv.git\n\
                      fetch = +refs/heads/*:refs/remotes/origin/*\n";
/// The refspec of [`ORIGIN`], for remotes with other URLs.
const FETCH: &str = "fetch = +refs/heads/*:refs/remotes/origin/*\n";

/// A client whose `main` is at `c2`, and two server repositories `srv.git` and `srv2.git` whose
/// `main` is at its parent `c1`, as is the client's `origin/main`. `other.git` has the other
/// object format, and is empty.
///
/// The client has no remote until [`Fixture::configure()`].
struct Fixture {
    dir: tempfile::TempDir,
    server: Server,
    client: PathBuf,
    c1: String,
    c2: String,
}

/// What the scenarios compare between implementations.
#[derive(Debug, Clone, PartialEq, Eq)]
struct State {
    srv: String,
    srv2: String,
    tracking: String,
    reflogs: Vec<ReflogLine>,
}

impl Fixture {
    fn new(format: Format) -> Fixture {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let client = dir.path().join("client");
        git::init(&client, format, false);
        let c1 = git::commit(&client, "a", "a\n", "c1");
        for name in ["srv.git", "srv2.git"] {
            let srv = dir.path().join("root").join(name);
            git::init(&srv, format, true);
            git::run(&client, &["push", "--quiet", path(&srv), "main"]);
        }
        let other = match format {
            Format::Sha1 => Format::Sha256,
            Format::Sha256 => Format::Sha1,
        };
        git::init(&dir.path().join("root/other.git"), other, true);
        git::run(
            &client,
            &["update-ref", "-m", "start", "refs/remotes/origin/main", &c1],
        );
        let c2 = git::commit(&client, "b", "b\n", "c2");
        let server = Server::start(&dir.path().join("root"));
        Fixture {
            dir,
            server,
            client,
            c1,
            c2,
        }
    }

    fn srv(&self, name: &str) -> PathBuf {
        self.dir.path().join("root").join(name)
    }

    /// `text` with the places of the test replaced: `{base}` is the server's URL, `{base0}` the
    /// same place written in another way, and `{dead}` a URL where nothing listens.
    fn expand(&self, text: &str) -> String {
        let port = self.server.port();
        let mut text = text
            .replace("{base}", &format!("http://127.0.0.1:{port}"))
            .replace("{base0}", &format!("http://127.0.0.1:0{port}"));
        if text.contains("{dead}") {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a port");
            let port = listener.local_addr().expect("local address").port();
            text = text.replace("{dead}", &format!("http://127.0.0.1:{port}"));
        }
        text
    }

    fn config_path(&self) -> PathBuf {
        self.client.join(".git/config")
    }

    /// Append `config`, expanded, to the client's configuration.
    fn configure(&self, config: &str) {
        let mut text = std::fs::read_to_string(self.config_path()).expect("read the configuration");
        text.push_str(&self.expand(config));
        std::fs::write(self.config_path(), text).expect("write the configuration");
    }

    fn state(&self) -> State {
        for name in ["srv.git", "srv2.git"] {
            git::fsck(&self.srv(name));
        }
        State {
            srv: git::refs(&self.srv("srv.git")),
            srv2: git::refs(&self.srv("srv2.git")),
            tracking: git::run(
                &self.client,
                &[
                    "for-each-ref",
                    "--format=%(objectname) %(refname)",
                    "refs/remotes/",
                    "refs/custom/",
                ],
            ),
            reflogs: remote_reflogs(&self.client),
        }
    }

    /// Run `request` with `driver` after appending `config` to the configuration, which is
    /// restored before the state is read, since git may fail on it.
    fn run(
        &self,
        driver: &dyn Driver,
        config: &str,
        request: &PushRequest,
    ) -> (Vec<Vec<PushResult>>, State) {
        let before = std::fs::read(self.config_path()).expect("read the configuration");
        self.configure(config);
        let report = driver.push_all(&self.client, request);
        std::fs::write(self.config_path(), before).expect("restore the configuration");
        let destinations = report
            .destinations
            .into_iter()
            .map(|results| results.iter().map(without_message).collect())
            .collect();
        (destinations, self.state())
    }

    fn to(&self, to: &str) -> Remote {
        match to.strip_prefix("url ") {
            Some(url) => Remote::Url(self.expand(url)),
            None => Remote::Named(to.to_owned()),
        }
    }

    /// A push of `c2` to `main`.
    fn request(&self, to: &str) -> PushRequest {
        PushRequest::new(
            self.to(to),
            vec![UpdateSpec::new(&self.c2, MAIN, Expect::FastForward)],
        )
    }

    /// The same push with gitperoxide, for its own result.
    fn push(&self, to: &str) -> Result<push::Outcome, push::Failure> {
        run_gitperoxide(
            &self.client,
            &self.to(to),
            vec![self.update(&self.c2, MAIN)],
            |prepare| prepare,
            &mut gix::progress::Discard,
        )
    }

    fn update(&self, local: &str, remote_ref: &str) -> push::Update {
        push::Update {
            local: Some(gix::ObjectId::from_hex(local.as_bytes()).expect("valid id")),
            remote_ref: remote_ref.try_into().expect("valid ref name"),
            expect: push::Expect::FastForward,
        }
    }

    /// Whether `main` of the server repository `name` was pushed.
    fn is_pushed(&self, name: &str) -> bool {
        git::rev_parse(&self.srv(name), MAIN).as_deref() == Some(self.c2.as_str())
    }
}

fn path(p: &Path) -> &str {
    p.to_str().expect("temporary paths are UTF-8")
}

fn failed() -> PushResult {
    PushResult::Error(String::new())
}

fn without_message(result: &PushResult) -> PushResult {
    match result {
        PushResult::Error(_) => failed(),
        PushResult::AuthenticationError(_) => PushResult::AuthenticationError(String::new()),
        other => other.clone(),
    }
}

/// Run the push `request` returns with both drivers from fresh fixtures that `prepare` changed,
/// check that they agree, and return the results per push URL, the state, and a fixture that is
/// in the state after the push by gitperoxide.
fn compare_request(
    format: Format,
    name: &str,
    config: &str,
    prepare: impl Fn(&Fixture),
    request: impl Fn(&Fixture) -> PushRequest,
) -> (Vec<Vec<PushResult>>, State, Fixture) {
    let run = |driver: &dyn Driver| {
        let fixture = Fixture::new(format);
        prepare(&fixture);
        let request = request(&fixture);
        let (results, state) = fixture.run(driver, config, &request);
        (results, state, fixture)
    };
    let (git_results, git_state, _) = run(&GitCli);
    let (results, state, fixture) = run(&Gitperoxide);
    assert_eq!(
        (&git_results, &git_state),
        (&results, &state),
        "{format:?} {name}: git and gitperoxide disagree"
    );
    (results, state, fixture)
}

/// Check that pushing `c2` to `to` with `config` gives the same with both drivers: one result
/// for each push URL in `results`, `srv.git` and `srv2.git` pushed as `pushed` says, and
/// `origin/main` updated, with a reflog line, if `tracked`.
fn check(
    name: &str,
    to: &str,
    config: &str,
    prepare: impl Fn(&Fixture),
    results: &[PushResult],
    pushed: [bool; 2],
    tracked: bool,
) {
    for format in Format::ALL {
        let (found, state, f) = compare_request(format, name, config, &prepare, |f| f.request(to));
        let found: Vec<PushResult> = found.into_iter().flatten().collect();
        assert_eq!(found, results, "{format:?} {name}");
        assert_eq!(
            [f.is_pushed("srv.git"), f.is_pushed("srv2.git")],
            pushed,
            "{format:?} {name}"
        );
        let value = if tracked { &f.c2 } else { &f.c1 };
        assert_eq!(
            state.tracking,
            format!("{value} refs/remotes/origin/main"),
            "{format:?} {name}"
        );
        let last = state.reflogs.last().expect("a reflog of origin/main");
        assert_eq!(
            last.message,
            if tracked { "update by push" } else { "start" },
            "{format:?} {name}"
        );
    }
}

/// Like git since 2.56, a push to a URL updates the remote-tracking refs of the only remote that
/// has it as a push URL, comparing the URLs as they are written after rewriting.
#[test]
fn url_pushes_update_the_tracking_refs_of_the_only_matching_remote() {
    let srv = "url {base}/srv.git";
    let cases: &[(&str, &str, &str, bool)] = &[
        ("matching remote", srv, ORIGIN, true),
        (
            "two matching remotes",
            srv,
            &format!("{ORIGIN}[remote \"other\"]\nurl = {{base}}/srv.git\n"),
            false,
        ),
        (
            "second match through insteadOf",
            srv,
            &format!(
                "{ORIGIN}[url \"{{base}}/\"]\ninsteadOf = alias:\n\
                 [remote \"other\"]\nurl = alias:srv.git\n"
            ),
            false,
        ),
        (
            "second match with an unknown tagOpt",
            srv,
            &format!("{ORIGIN}[remote \"other\"]\nurl = {{base}}/srv.git\ntagOpt = bogus\n"),
            false,
        ),
        (
            "matching pushurl",
            srv,
            &format!(
                "[remote \"origin\"]\nurl = {{base}}/zz.git\npushurl = {{base}}/srv.git\n{FETCH}"
            ),
            true,
        ),
        (
            "matching url, other pushurl",
            srv,
            &format!("{ORIGIN}pushurl = {{base}}/zz.git\n"),
            false,
        ),
        (
            "second url matches",
            srv,
            &format!("[remote \"origin\"]\nurl = {{base}}/zz.git\nurl = {{base}}/srv.git\n{FETCH}"),
            true,
        ),
        (
            "pushInsteadOf leaves the other url out",
            srv,
            &format!(
                "{ORIGIN}[url \"{{base}}/yy\"]\npushInsteadOf = {{base}}/zz\n\
                 [remote \"other\"]\nurl = {{base}}/zz.git\nurl = {{base}}/srv.git\n"
            ),
            true,
        ),
        (
            "insteadOf of the same length",
            "url x:srv.git",
            &format!(
                "{ORIGIN}[url \"{{base}}/\"]\ninsteadOf = y:\n[url \"{{dead}}/\"]\ninsteadOf = x:\n\
                 [url \"{{base}}/\"]\ninsteadOf = x:\n"
            ),
            true,
        ),
        (
            "rewritten destination",
            "url alias:srv.git",
            &format!("{ORIGIN}[url \"{{base}}/\"]\ninsteadOf = alias:\n"),
            true,
        ),
        (
            "rewritten to another spelling",
            "url alias:srv.git",
            &format!("{ORIGIN}[url \"{{base0}}/\"]\ninsteadOf = alias:\n"),
            false,
        ),
        (
            "remote with another spelling",
            srv,
            &format!("[remote \"origin\"]\nurl = {{base0}}/srv.git\n{FETCH}"),
            false,
        ),
        (
            "no matching remote",
            srv,
            &format!("[remote \"origin\"]\nurl = {{base}}/zz.git\n{FETCH}"),
            false,
        ),
        (
            "refspec for other refs",
            srv,
            "[remote \"origin\"]\nurl = {base}/srv.git\n\
             fetch = +refs/heads/x/*:refs/remotes/origin/*\n",
            false,
        ),
        (
            "remote name git ignores",
            srv,
            &format!("[remote \"/x\"]\nurl = {{base}}/srv.git\n{FETCH}"),
            false,
        ),
    ];
    for (name, to, config, tracked) in cases {
        check(
            name,
            to,
            config,
            |_| {},
            &[PushResult::Ok],
            [true, false],
            *tracked,
        );
    }
}

#[test]
fn url_pushes_that_send_no_new_value() {
    for format in Format::ALL {
        let to = "url {base}/srv.git";
        // Up to date with a stale remote-tracking ref.
        let (results, state, f) = compare_request(
            format,
            "up to date",
            ORIGIN,
            |f| {
                git::run(
                    &f.client,
                    &["push", "--quiet", path(&f.srv("srv.git")), "main"],
                );
            },
            |f| f.request(to),
        );
        assert_eq!(results, [[PushResult::UpToDate]], "{format:?}");
        assert!(state.tracking.contains(&f.c2), "{format:?}");

        let (results, state, _) = compare_request(
            format,
            "deletion",
            ORIGIN,
            |f| {
                let srv = f.srv("srv.git");
                git::run(&srv, &["config", "receive.denyDeleteCurrent", "ignore"]);
            },
            |f| {
                PushRequest::new(
                    f.to(to),
                    vec![UpdateSpec::delete(MAIN, Expect::FastForward)],
                )
            },
        );
        assert_eq!(results, [[PushResult::Ok]], "{format:?}");
        assert_eq!(state.tracking, "", "{format:?}");

        let (results, state, f) =
            compare_request(format, "rejected", ORIGIN, move_srv_elsewhere, |f| {
                f.request(to)
            });
        assert_eq!(
            results,
            [[PushResult::Rejected(Rejection::FetchFirst)]],
            "{format:?}"
        );
        assert!(state.tracking.contains(&f.c1), "{format:?}");
    }
}

/// Point `main` of `srv.git` at a commit the client does not have.
fn move_srv_elsewhere(f: &Fixture) {
    let srv = f.srv("srv.git");
    let commit = git::commit_tree(&srv, &format!("{MAIN}^{{tree}}"), &[MAIN], "elsewhere");
    git::run(&srv, &["update-ref", MAIN, &commit]);
}

/// git takes a URL that is also the name of a remote for the name. `prepare_url` does not: the
/// push goes to the URL, and no remote-tracking refs are updated.
#[test]
fn urls_that_are_also_names_of_remotes_are_urls() {
    for format in Format::ALL {
        let f = Fixture::new(format);
        f.configure(&format!(
            "{ORIGIN}[remote \"{{base}}/srv.git\"]\nurl = {{base}}/srv2.git\n"
        ));
        f.push("url {base}/srv.git").expect("push succeeds");
        assert!(f.is_pushed("srv.git") && !f.is_pushed("srv2.git"));
        assert!(f.state().tracking.contains(&f.c1), "{format:?}");
    }
    // The older formats, as files. Windows does not allow `:` in their names.
    if cfg!(unix) {
        for dir in ["remotes", "branches"] {
            let f = Fixture::new(Format::Sha1);
            f.configure(&format!(
                "{ORIGIN}[url \"{{base}}/\"]\ninsteadOf = alias:\n"
            ));
            let dir = f.client.join(".git").join(dir);
            std::fs::create_dir_all(&dir).expect("create directory");
            std::fs::write(dir.join("alias:srv.git"), "").expect("write file");
            f.push("url alias:srv.git").expect("push succeeds");
            assert!(f.is_pushed("srv.git"));
            assert!(f.state().tracking.contains(&f.c1));
        }
    }
}

#[test]
fn named_pushes_go_to_every_push_url() {
    let ok = PushResult::Ok;
    let both = "pushurl = {base}/srv.git\npushurl = {base}/srv2.git\n";
    check(
        "two pushurls",
        "origin",
        &format!("{ORIGIN}{both}"),
        |_| {},
        &[ok.clone(), ok.clone()],
        [true, true],
        true,
    );
    check(
        "two urls",
        "origin",
        &format!("{ORIGIN}url = {{base}}/srv2.git\n"),
        |_| {},
        &[ok.clone(), ok.clone()],
        [true, true],
        true,
    );
    check(
        "only a pushurl",
        "origin",
        &format!("[remote \"origin\"]\npushurl = {{base}}/srv.git\n{FETCH}"),
        |_| {},
        std::slice::from_ref(&ok),
        [true, false],
        true,
    );
    check(
        "pushInsteadOf",
        "origin",
        &format!(
            "[remote \"origin\"]\nurl = alias:srv.git\n{FETCH}\
             [url \"{{base}}/\"]\npushInsteadOf = alias:\n[url \"{{dead}}/\"]\ninsteadOf = alias:\n"
        ),
        |_| {},
        std::slice::from_ref(&ok),
        [true, false],
        true,
    );
    check(
        "insteadOf of the same length",
        "origin",
        &format!(
            "[remote \"origin\"]\nurl = x:srv.git\n{FETCH}[url \"{{base}}/\"]\ninsteadOf = y:\n\
             [url \"{{dead}}/\"]\ninsteadOf = x:\n[url \"{{base}}/\"]\ninsteadOf = x:\n"
        ),
        |_| {},
        std::slice::from_ref(&ok),
        [true, false],
        true,
    );
    check(
        "pushInsteadOf on some urls",
        "origin",
        &format!(
            "[remote \"origin\"]\nurl = alias:srv.git\nurl = {{base}}/srv2.git\n{FETCH}\
             [url \"{{base}}/\"]\npushInsteadOf = alias:\n"
        ),
        |_| {},
        std::slice::from_ref(&ok),
        [true, false],
        true,
    );
    check(
        "pushInsteadOf with an empty result",
        "origin",
        &format!(
            "[remote \"origin\"]\nurl = {{base}}/srv.git\nurl = alias:\n{FETCH}\
             [url \"\"]\npushInsteadOf = alias:\n[url \"{{base}}/srv2.git\"]\ninsteadOf = alias:\n"
        ),
        |_| {},
        &[ok.clone(), ok],
        [true, true],
        true,
    );
}

/// A failure before the remote sent its refs stops the push; one after it does not. What was
/// pushed to the URLs before it remains.
#[test]
fn named_pushes_stop_or_continue_after_failures_as_git_does() {
    let ok = PushResult::Ok;
    let config = |first: &str, second: &str| {
        format!("{ORIGIN}pushurl = {{base}}/{first}\npushurl = {{base}}/{second}\n")
            .replace("{base}/dead", "{dead}/dead")
    };
    let both = config("srv.git", "srv2.git");
    let nothing = |_: &Fixture| {};
    check(
        "first cannot be reached",
        "origin",
        &config("dead", "srv.git"),
        nothing,
        &[failed(), failed()],
        [false, false],
        false,
    );
    check(
        "second cannot be reached",
        "origin",
        &config("srv.git", "dead"),
        nothing,
        &[ok.clone(), failed()],
        [true, false],
        true,
    );
    check(
        "first rejects",
        "origin",
        &both,
        move_srv_elsewhere,
        &[PushResult::Rejected(Rejection::FetchFirst), ok.clone()],
        [false, true],
        true,
    );
    check(
        "first fails the POST",
        "origin",
        &both,
        |f| f.server.fail_posts("srv.git"),
        &[failed(), ok.clone()],
        [false, true],
        true,
    );
    check(
        "first cannot unpack",
        "origin",
        &both,
        cannot_unpack,
        &[
            PushResult::Rejected(Rejection::Remote("unpacker error".into())),
            ok.clone(),
        ],
        [false, true],
        true,
    );
    check(
        "first has another object format",
        "origin",
        &config("other.git", "srv2.git"),
        nothing,
        &[failed(), ok.clone()],
        [false, true],
        true,
    );
    check(
        "first answers with protocol v2",
        "origin",
        &both,
        |f| {
            let lines = ["version 2\n", "agent=x\n"];
            f.server.advertise("srv.git", &lines);
        },
        &[failed(), ok.clone()],
        [false, true],
        true,
    );
    // Here gix fails as it reads the refs, and the push stops. git reads the ids of a format it does
    // not know as SHA-1, and pushes to the next URL.
    let f = Fixture::new(Format::Sha1);
    f.configure(&both.replace("{base}/", &f.server.url("")));
    let zero = "0".repeat(40);
    let line = format!("{zero} capabilities^{{}}\0report-status object-format=sha9\n");
    f.server.advertise("srv.git", &[&line]);
    let failure = f.push("origin").expect_err("no format that is known");
    assert!(
        matches!(&*failure.error, push::Error::Handshake(_)),
        "{failure:?}"
    );
    assert_eq!(failure.not_tried.len(), 1);
    assert!(!f.is_pushed("srv2.git"));
}

/// Make `srv.git` fail to unpack any pack.
fn cannot_unpack(f: &Fixture) {
    git::run(&f.srv("srv.git"), &["config", "receive.maxInputSize", "1"]);
}

/// How gitperoxide reports pushes of which some URLs failed.
#[test]
fn failures_tell_the_result_of_every_url() {
    let config =
        |first: &str, second: &str| format!("{ORIGIN}pushurl = {first}\npushurl = {second}\n");
    let push = |config: &str, prepare: &dyn Fn(&Fixture)| {
        let f = Fixture::new(Format::Sha1);
        prepare(&f);
        f.configure(config);
        let result = f.push("origin");
        (f, result)
    };
    let (srv, srv2) = ("{base}/srv.git", "{base}/srv2.git");

    let (f, result) = push(&config(srv, srv2), &|_| {});
    let outcome = result.expect("push succeeds");
    let urls: Vec<String> = outcome
        .destinations
        .iter()
        .map(|destination| destination.url.to_string())
        .collect();
    assert_eq!(urls, [f.expand(srv), f.expand(srv2)]);

    let (f, result) = push(&config("{dead}/x.git", srv), &|_| {});
    let failure = result.expect_err("nothing listens there");
    assert!(matches!(*failure.error, push::Error::Handshake(_)));
    assert_eq!(failure.destinations.len(), 1);
    assert!(failure.destinations[0].updates.is_empty());
    assert!(failure.destinations[0].error.is_some());
    assert_eq!(failure.not_tried, [f.expand(srv)]);
    let message = failure.to_string();
    assert_eq!(
        message,
        format!("could not push to {}", failure.destinations[0].url)
    );

    let (_, result) = push(&config(srv, srv2), &|f| f.server.fail_posts("srv.git"));
    let failure = result.expect_err("the POST fails");
    assert!(matches!(*failure.error, push::Error::Io(_)), "{failure:?}");
    let [first, second] = failure.destinations.as_slice() else {
        panic!("two URLs were tried: {failure:?}");
    };
    assert_eq!(first.updates[0].status, push::Status::Failed);
    assert_eq!(second.updates[0].status, push::Status::Ok);
    assert!(second.error.is_none() && failure.not_tried.is_empty());

    let (_, result) = push(&config(srv, srv2), &cannot_unpack);
    let failure = result.expect_err("unpacking fails");
    assert!(matches!(*failure.error, push::Error::RemoteUnpack(_)));
    assert!(matches!(
        &failure.destinations[0].updates[0].status,
        push::Status::Rejected(push::Rejection::Remote(_))
    ));

    let (_, result) = push(&config(srv, srv2), &|f| {
        f.server.advertise("srv.git", &["version 2\n", "agent=x\n"]);
    });
    let failure = result.expect_err("protocol v2 has no push");
    assert!(
        matches!(&*failure.error, push::Error::Protocol(message) if message.contains("v2")),
        "{failure:?}"
    );
}

/// The push does not go on to the next URL after it was interrupted.
#[test]
fn interrupted_pushes_leave_later_urls_out() {
    let interrupt: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
    let f = Fixture::new(Format::Sha1);
    f.configure(&format!("{ORIGIN}url = {{base}}/srv2.git\n"));
    let repo = gitperoxide_testsuite::driver::open(&f.client);
    // Set up the HTTP client through the driver once, so that its crypto provider is installed.
    gitperoxide_testsuite::tls::install_crypto_provider();
    let failure = push::prepare(&repo, "origin".into())
        .with_http_client(Box::new(|builder| {
            interrupt.store(true, Ordering::Relaxed);
            Ok(builder)
        }))
        .update(f.update(&f.c2, MAIN))
        .execute(&mut gix::progress::Discard, interrupt)
        .expect_err("the push is interrupted");
    assert!(matches!(*failure.error, push::Error::Interrupted));
    assert_eq!(failure.destinations.len(), 1);
    assert_eq!(failure.not_tried, [f.expand("{base}/srv2.git")]);
    assert!(!f.is_pushed("srv.git") && !f.is_pushed("srv2.git"));

    let failure = push::prepare(&repo, "origin".into())
        .update(f.update(&f.c2, MAIN))
        .execute(&mut gix::progress::Discard, interrupt)
        .expect_err("the push is interrupted from the start");
    assert!(failure.destinations.is_empty() && failure.not_tried.is_empty());
}

/// When sending fails, the remote-tracking refs of updates the remote already had are updated.
#[test]
fn failed_sends_update_the_tracking_refs_of_up_to_date_refs() {
    type Prepare = fn(&Fixture);
    let cases: [(&str, bool, Prepare, PushResult); 3] = [
        (
            "the POST fails",
            false,
            |f| f.server.fail_posts("srv.git"),
            failed(),
        ),
        (
            "unpacking fails",
            false,
            cannot_unpack,
            PushResult::Rejected(Rejection::Remote("unpacker error".into())),
        ),
        (
            "atomic is not supported",
            true,
            |f| {
                let srv = f.srv("srv.git");
                git::run(&srv, &["config", "receive.advertiseAtomic", "false"]);
            },
            failed(),
        ),
    ];
    for format in Format::ALL {
        for (name, atomic, prepare, result) in &cases {
            let (results, state, f) = compare_request(
                format,
                name,
                ORIGIN,
                |f| {
                    git::run(
                        &f.client,
                        &["push", "--quiet", path(&f.srv("srv.git")), "main"],
                    );
                    git::commit(&f.client, "c", "c\n", "c3");
                    prepare(f);
                },
                |f| {
                    let c3 = git::run(&f.client, &["rev-parse", "HEAD"]);
                    let mut request = PushRequest::new(
                        f.to("origin"),
                        vec![
                            UpdateSpec::new(&f.c2, MAIN, Expect::FastForward),
                            UpdateSpec::new(&c3, NEW, Expect::FastForward),
                        ],
                    );
                    request.atomic = *atomic;
                    request
                },
            );
            assert_eq!(
                results,
                [[PushResult::UpToDate, result.clone()]],
                "{format:?} {name}"
            );
            assert_eq!(
                state.tracking,
                format!("{} refs/remotes/origin/main", f.c2),
                "{format:?} {name}"
            );
        }
    }
}

/// Settings that send the push elsewhere, or with which git does not push, are refused before
/// anything is sent.
#[test]
fn settings_that_change_where_a_push_goes_are_refused() {
    let srv = "url {base}/srv.git";
    let with = |config: &str| format!("{ORIGIN}{config}\n");
    // Whether git fails, too. It pushes to the remotes of a group instead.
    let cases: &[(&str, &str, String, bool)] = &[
        (
            "group",
            "origin",
            with("[remote \"other\"]\nurl = {base}/srv2.git\n[remotes]\norigin = other"),
            false,
        ),
        (
            "group in another case, which variable names do not have",
            "origin",
            with("[remote \"other\"]\nurl = {base}/srv2.git\n[remotes]\nOrigin = other"),
            false,
        ),
        ("helper", "origin", with("vcs = x"), true),
        ("helper without a name", "origin", with("vcs ="), true),
        ("mirror", "origin", with("mirror"), true),
        (
            "forbidden protocol, by name",
            "origin",
            with("[protocol \"http\"]\nallow = never"),
            true,
        ),
        (
            "forbidden protocol, by URL",
            srv,
            with("[protocol]\nallow = Never"),
            true,
        ),
        (
            "unknown credentialsInUrl, by name",
            "origin",
            with("[transfer]\ncredentialsInUrl = bogus"),
            true,
        ),
        (
            "unknown credentialsInUrl, by URL",
            srv,
            with("[transfer]\ncredentialsInUrl = bogus"),
            true,
        ),
        (
            "password in the url, not in the pushurl",
            "origin",
            format!(
                "[remote \"origin\"]\nurl = http://u:p@127.0.0.1/x\npushurl = {{base}}/srv.git\n\
                 {FETCH}[transfer]\ncredentialsInUrl = die\n"
            ),
            true,
        ),
        (
            "password from insteadOf, not from pushInsteadOf",
            "url alias:srv.git",
            with(
                "[url \"http://u:p@127.0.0.1/\"]\ninsteadOf = alias:\n\
                 [url \"{base}/\"]\npushInsteadOf = alias:\n[transfer]\ncredentialsInUrl = die",
            ),
            true,
        ),
    ];
    for (name, to, config, git_fails) in cases {
        let f = Fixture::new(Format::Sha1);
        let before = f.state();
        if *git_fails {
            let (results, state) = f.run(&GitCli, config, &f.request(to));
            assert_eq!(results, [[failed()]], "git: {name}");
            assert_eq!(state, before, "git: {name}");
        }
        f.configure(config);
        let failure = f.push(to).expect_err(name);
        assert!(
            matches!(*failure.error, push::Error::Unsupported(_)),
            "{name}: {failure:?}"
        );
        assert!(failure.destinations.is_empty(), "{name}");
        assert!(f.server.requests().is_empty(), "{name}: something was sent");
    }

    // The same settings where they do not apply.
    let applies_not = with(
        "mirror = true\nmirror = false\n[remotes]\nother = x\nempty =\n\
         [protocol]\nallow = never\n[protocol \"http\"]\nallow = ALWAYS\n\
         [protocol \"ssh\"]\nallow = bogus\n[transfer]\ncredentialsInUrl = die",
    );
    check(
        "settings that do not apply",
        "origin",
        &applies_not,
        |_| {},
        &[PushResult::Ok],
        [true, false],
        true,
    );
}

/// `protocol.<scheme>.allow=user` forbids URLs the remote chooses.
#[test]
fn redirects_to_protocols_only_for_the_user_are_not_followed() {
    let config = format!("{ORIGIN}[protocol \"http\"]\nallow = user\n");
    let to_srv2 = |f: &Fixture| {
        f.server.redirect(
            "srv.git",
            Redirect {
                status: 302,
                to: f.expand("{base}/srv2.git"),
                exact: false,
                methods: Vec::new(),
            },
        );
    };
    check(
        "redirect",
        "origin",
        &config,
        to_srv2,
        &[failed()],
        [false, false],
        false,
    );
    check(
        "no redirect",
        "origin",
        &config,
        |_| {},
        &[PushResult::Ok],
        [true, false],
        true,
    );
}

/// Write a hook that adds a line to a file, and return that file.
fn write_hook(f: &Fixture, hook: &Path) -> PathBuf {
    let ran = f.dir.path().join("ran");
    std::fs::create_dir_all(hook.parent().expect("a parent")).expect("create directory");
    let script = format!("#!/bin/sh\necho ran >> '{}'\n", git::shell_path(&ran));
    std::fs::write(hook, script).expect("write hook");
    #[cfg(unix)]
    set_mode(hook, 0o755);
    ran
}

/// Write a hook that would stop the push.
fn write_failing_hook(hook: &Path) {
    std::fs::create_dir_all(hook.parent().expect("a parent")).expect("create directory");
    std::fs::write(hook, "#!/bin/sh\nexit 1\n").expect("write hook");
    #[cfg(unix)]
    set_mode(hook, 0o755);
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("set the mode");
}

/// Where git runs a `pre-push` hook, nothing is sent, unless the caller goes on without it.
#[test]
fn pushes_with_a_hook_are_refused() {
    let configured = "[hook \"x\"]\nevent = pre-push\ncommand = echo ran >> ../ran\n";
    let cases = [
        ("file", Some(".git/hooks/pre-push"), ""),
        (
            "core.hooksPath",
            Some("my hooks/pre-push"),
            "[core]\nhooksPath = my hooks\n",
        ),
        ("configuration", None, configured),
    ];
    for (name, hook, config) in cases {
        for (value, pushed) in [("new", true), ("up to date", false)] {
            let name = format!("{name}, {value}");
            let fixture = || {
                let f = Fixture::new(Format::Sha1);
                if let Some(hook) = hook {
                    write_hook(&f, &f.client.join(hook));
                }
                f.configure(&format!("{ORIGIN}{config}"));
                let ran = f.dir.path().join("ran");
                (f, ran)
            };
            let commit = |f: &Fixture| if pushed { f.c2.clone() } else { f.c1.clone() };

            let (f, ran) = fixture();
            let update = UpdateSpec::new(&commit(&f), MAIN, Expect::FastForward);
            let request = PushRequest::new(f.to("origin"), vec![update]);
            f.run(&GitCli, "", &request);
            assert!(ran.exists(), "git runs the hook: {name}");
            assert_eq!(f.is_pushed("srv.git"), pushed, "git: {name}");

            let (f, ran) = fixture();
            let before = f.state();
            let push = |skip: bool| {
                run_gitperoxide(
                    &f.client,
                    &f.to("origin"),
                    vec![f.update(&commit(&f), MAIN)],
                    |prepare| prepare.skip_hooks(skip),
                    &mut gix::progress::Discard,
                )
            };
            let failure = push(false).expect_err(&name);
            let push::Error::Unsupported(what) = &*failure.error else {
                panic!("{name}: {failure:?}");
            };
            assert!(what.contains("pre-push"), "{name}: {what}");
            assert!(failure.destinations.is_empty(), "{name}");
            assert!(f.server.requests().is_empty(), "{name}: something was sent");
            assert_eq!(f.state(), before, "{name}");

            push(true).expect(&name);
            assert_eq!(f.is_pushed("srv.git"), pushed, "{name}");
            assert!(!ran.exists(), "{name}: the hook was run");
        }
    }
}

/// Push with git, and with gitperoxide from a fresh fixture. Returns whether git ran the hook,
/// whether it pushed, and whether gitperoxide refused.
fn hook_case(prepare: &dyn Fn(&Fixture)) -> (bool, bool, bool) {
    let f = Fixture::new(Format::Sha1);
    prepare(&f);
    f.run(&GitCli, "", &f.request("origin"));
    let ran = f.dir.path().join("ran").exists();
    let pushed = f.is_pushed("srv.git");

    let f = Fixture::new(Format::Sha1);
    prepare(&f);
    let refused = match f.push("origin") {
        Ok(_) => false,
        Err(failure) => {
            assert!(matches!(*failure.error, push::Error::Unsupported(_)));
            true
        }
    };
    assert_eq!(f.is_pushed("srv.git"), !refused);
    assert!(!f.dir.path().join("ran").exists(), "gitperoxide ran a hook");
    (ran, pushed, refused)
}

/// Settings that decide whether and where git finds hooks: gitperoxide refuses where git runs one.
#[test]
fn hooks_are_found_where_git_finds_them() {
    let hook = "[hook \"x\"]\nevent = pre-push\ncommand = echo ran >> ../ran\n";
    let cases: &[(&str, &[&str], String, bool)] = &[
        (
            "optional directory",
            &["my/pre-push"],
            "[core]\nhooksPath = :(optional)my\n".into(),
            true,
        ),
        (
            "optional directory without the hook",
            &["my/pre-commit", ".git/hooks/pre-push"],
            "[core]\nhooksPath = :(optional)my\n".into(),
            false,
        ),
        (
            "optional directory that is missing",
            &[".git/hooks/pre-push"],
            "[core]\nhooksPath = :(optional)my\n".into(),
            true,
        ),
        (
            "optional directory without a name",
            &[".git/hooks/pre-push"],
            "[core]\nhooksPath = :(optional)\n".into(),
            true,
        ),
        (
            "empty path",
            &[".git/hooks/pre-push"],
            "[core]\nhooksPath =\n".into(),
            false,
        ),
        (
            "event turned off",
            &[],
            format!("{hook}[hook \"pre-push\"]\nenabled = false\n"),
            false,
        ),
        (
            "event turned off, with a file",
            &[".git/hooks/pre-push"],
            "[hook \"pre-push\"]\nenabled = false\n".into(),
            false,
        ),
        (
            "turned on without a value",
            &[],
            format!("{hook}enabled = false\nenabled\n"),
            true,
        ),
        (
            "name of an event that is a hook",
            &[],
            format!("{hook}[hook \"pre-push\"]\nenabled = false\ncommand = true\n"),
            true,
        ),
    ];
    for (name, files, config, expected) in cases {
        let (ran, pushed, refused) = hook_case(&|f| {
            for file in *files {
                write_hook(f, &f.client.join(file));
            }
            f.configure(&format!("{ORIGIN}{config}"));
        });
        assert_eq!((ran, pushed), (*expected, true), "git: {name}");
        assert_eq!(refused, *expected, "{name}");
    }

    // git finds this too, and gitperoxide cannot tell.
    let (ran, _, refused) = hook_case(&|f| {
        std::fs::write(f.client.join(".git/more"), hook).expect("write configuration");
        let top = git::run(&f.client, &["rev-parse", "--show-toplevel"]);
        f.configure(&format!(
            "{ORIGIN}[includeIf \"worktree:{top}\"]\npath = more\n"
        ));
    });
    assert!(ran && refused);
    // The drivers open repositories without includes.
    let options = || {
        let mut permissions = gix::open::Permissions::isolated();
        permissions.config.includes = true;
        gix::open::Options::isolated().permissions(permissions)
    };
    for (condition, expected) in [("hostname:*", true), ("hostname:no such host", false)] {
        let configure = |f: &Fixture| {
            std::fs::write(f.client.join(".git/more"), hook).expect("write configuration");
            f.configure(&format!(
                "{ORIGIN}[includeIf \"{condition}\"]\npath = more\n"
            ));
        };
        let f = Fixture::new(Format::Sha1);
        configure(&f);
        f.run(&GitCli, "", &f.request("origin"));
        assert_eq!(f.dir.path().join("ran").exists(), expected, "{condition}");
        let f = Fixture::new(Format::Sha1);
        configure(&f);
        let repo = gix::open_opts(&f.client, options()).expect("open client");
        let result = push::prepare(&repo, "origin".into())
            .update(f.update(&f.c2, MAIN))
            .execute(
                &mut gix::progress::Discard,
                &std::sync::atomic::AtomicBool::new(false),
            );
        let refused = matches!(&result, Err(failure)
            if matches!(&*failure.error, push::Error::Unsupported(what) if what.contains("hook")));
        assert_eq!(
            (refused, result.is_ok()),
            (expected, !expected),
            "{condition}: {result:?}"
        );
    }
    let f = Fixture::new(Format::Sha1);
    f.configure(&format!(
        "{ORIGIN}[core]\nhooksPath = %(prefix)/no-such-directory\n"
    ));
    let failure = f.push("origin").expect_err("git is not looked for");
    assert!(
        matches!(&*failure.error, push::Error::Unsupported(what) if what.contains("%(prefix)")),
        "{failure:?}"
    );
}

/// What git does not run as a `pre-push` hook does not stop a push.
#[test]
fn files_and_settings_that_are_no_hook_for_a_push_do_not_stop_it() {
    let hook = "[hook \"x\"]\ncommand = exit 1\n";
    let cases = [
        ("sample", Some("pre-push.sample"), String::new()),
        ("another hook", Some("pre-commit"), String::new()),
        ("another event", None, format!("{hook}event = pre-commit\n")),
        (
            "disabled",
            None,
            format!("{hook}event = pre-push\nenabled = false\n"),
        ),
    ];
    for (name, file, config) in cases {
        check(
            name,
            "origin",
            &format!("{ORIGIN}{config}"),
            |f| {
                if let Some(file) = file {
                    write_failing_hook(&f.client.join(".git/hooks").join(file));
                }
            },
            &[PushResult::Ok],
            [true, false],
            true,
        );
    }
    #[cfg(unix)]
    check(
        "not executable",
        "origin",
        ORIGIN,
        |f| {
            let hook = f.client.join(".git/hooks/pre-push");
            write_failing_hook(&hook);
            set_mode(&hook, 0o644);
        },
        &[PushResult::Ok],
        [true, false],
        true,
    );
}

/// Settings on which git fails when it looks for hooks are read only if hooks are not skipped.
#[test]
fn hooks_that_cannot_be_read_are_refused_unless_skipped() {
    for config in [
        "[hook \"x\"]\nevent\n",
        "[hook \"x\"]\nevent = post-commit\n",
        "[core]\nhooksPath\n",
        // Where the hooks for all events of a push are turned off, too.
        "[hook \"pre-push\"]\nenabled = false\n[hook \"reference-transaction\"]\n\
         enabled = false\n[core]\nhooksPath\n",
    ] {
        let (_, pushed, refused) = hook_case(&|f| f.configure(&format!("{ORIGIN}{config}")));
        assert!(!pushed, "git fails: {config}");
        assert!(refused, "{config}");

        let f = Fixture::new(Format::Sha1);
        f.configure(&format!("{ORIGIN}{config}"));
        run_gitperoxide(
            &f.client,
            &f.to("origin"),
            vec![f.update(&f.c2, MAIN)],
            |prepare| prepare.skip_hooks(true),
            &mut gix::progress::Discard,
        )
        .expect(config);
        assert!(f.is_pushed("srv.git"), "{config}");
    }

    // git finds a directory with the name of the hook, and fails to run it.
    #[cfg(unix)]
    {
        let (_, pushed, refused) = hook_case(&|f| {
            std::fs::create_dir_all(f.client.join(".git/hooks/pre-push")).expect("a directory");
            f.configure(ORIGIN);
        });
        assert!(!pushed && refused);
    }
}

#[test]
fn missing_remotes_and_urls_are_errors() {
    let f = Fixture::new(Format::Sha1);
    f.configure("[remote \"none\"]\nfetch = a\n[remote \"/x\"]\nurl = {base}/srv.git\n");
    for name in ["missing", "", "/x"] {
        let failure = f.push(name).expect_err("there is no such remote");
        assert!(
            matches!(*failure.error, push::Error::RemoteNotFound),
            "{name}: {failure:?}"
        );
    }
    let failure = f.push("none").expect_err("the remote has no URL");
    assert!(matches!(*failure.error, push::Error::NoPushUrl));
}

/// With several push URLs, a value that cannot be pushed is refused before connecting.
#[test]
fn values_that_cannot_be_pushed_are_refused_before_the_first_of_several_urls() {
    let f = Fixture::new(Format::Sha1);
    f.configure(&format!("{ORIGIN}url = {{base}}/srv2.git\n"));
    let tree = git::run(&f.client, &["rev-parse", "HEAD^{tree}"]);
    let failure = run_gitperoxide(
        &f.client,
        &f.to("origin"),
        vec![f.update(&f.c2, MAIN), f.update(&tree, NEW)],
        |prepare| prepare,
        &mut gix::progress::Discard,
    )
    .expect_err("trees are not supported");
    assert!(matches!(*failure.error, push::Error::Unsupported(_)));
    assert!(f.server.requests().is_empty());
}

/// Every case pushes with the fetch refspecs of `origin` given; the last value is whether
/// `origin/main` is updated.
#[test]
fn tracking_refs_follow_the_fetch_refspecs_as_git_does() {
    let default = "fetch = +refs/heads/*:refs/remotes/origin/*\n";
    let cases = [
        (
            "negative next to an exact refspec",
            "fetch = +refs/heads/main:refs/remotes/origin/main\nfetch = ^refs/heads/main\n"
                .to_owned(),
            false,
        ),
        (
            "abbreviated source",
            "fetch = main:refs/remotes/origin/main\n".to_owned(),
            false,
        ),
        (
            "negative for another ref",
            format!("{default}fetch = ^refs/heads/other\n"),
            true,
        ),
        (
            "source without a destination first",
            format!("fetch = refs/heads/main\n{default}"),
            true,
        ),
    ];
    for (name, fetch, tracked) in cases {
        check(
            name,
            "origin",
            &format!("[remote \"origin\"]\nurl = {{base}}/srv.git\n{fetch}"),
            |_| {},
            &[PushResult::Ok],
            [true, false],
            tracked,
        );
    }
}

/// Intended differences: which remote-tracking refs are updated where git 2.98 does not follow its
/// documentation, or a side effect of how it reads the configuration decides.
#[test]
fn intended_differences_in_which_tracking_refs_are_updated() {
    let srv = "url {base}/srv.git";
    // Whether git updates `origin/main`, and whether gitperoxide does.
    let cases = [
        (
            "negative refspec next to a pattern",
            "origin",
            format!("{ORIGIN}fetch = ^refs/heads/main\n"),
            true,
            false,
        ),
        (
            "negative refspec for another ref",
            "origin",
            format!("{ORIGIN}fetch = +refs/foo/*:refs/heads/*\nfetch = ^refs/foo/main\n"),
            false,
            true,
        ),
        (
            "empty destination first",
            "origin",
            format!("[remote \"origin\"]\nurl = {{base}}/srv.git\nfetch = {MAIN}:\n{FETCH}"),
            false,
            true,
        ),
        (
            "remote with an empty name",
            srv,
            format!("{ORIGIN}[remote \"\"]\nurl = {{base}}/srv.git\n"),
            false,
            true,
        ),
    ];
    for format in Format::ALL {
        for (name, to, config, git_tracks, ours_tracks) in &cases {
            for (driver, tracks) in [
                (&GitCli as &dyn Driver, *git_tracks),
                (&Gitperoxide, *ours_tracks),
            ] {
                let f = Fixture::new(format);
                let (results, state) = f.run(driver, config, &f.request(to));
                assert_eq!(results, [[PushResult::Ok]], "{format:?} {name}");
                let value = if tracks { &f.c2 } else { &f.c1 };
                assert_eq!(
                    state.tracking,
                    format!("{value} refs/remotes/origin/main"),
                    "{format:?} {name} {}",
                    driver.name()
                );
            }
        }
    }
}

/// An intended difference: git takes the name of a remote without a `url` for a URL, so that
/// `pushInsteadOf` may add a place to push to. gitperoxide pushes to the `pushurl` only.
#[test]
fn names_of_remotes_with_only_a_pushurl_are_not_rewritten() {
    let config = format!(
        "[remote \"origin\"]\npushurl = {{base}}/srv.git\n{FETCH}\
         [url \"{{base}}/srv2.git\"]\npushInsteadOf = origin\n"
    );
    for (driver, srv2) in [(&GitCli as &dyn Driver, true), (&Gitperoxide, false)] {
        let f = Fixture::new(Format::Sha1);
        f.run(driver, &config, &f.request("origin"));
        assert!(f.is_pushed("srv.git"), "{}", driver.name());
        assert_eq!(f.is_pushed("srv2.git"), srv2, "{}", driver.name());
    }
}

/// Errors do not show passwords from the configuration or from a URL passed as a name, whether as
/// text or as debug output.
#[test]
fn errors_leave_passwords_out() {
    let mut cases: Vec<(String, String)> = Vec::new();
    for url in [
        "https://u:se%zzcret@h/x",
        "https://u:secret@h:port/x",
        "https://u:secret@[h/x",
        "https://u:secret@/x",
        "https://u:secret@h h/x",
        "https://u:secret@h/x",
    ] {
        let config = format!("[remote \"origin\"]\nurl = \"{url}\"\n");
        cases.push(("origin".into(), config.clone()));
        cases.push((format!("url {url}"), config));
    }
    let name = "https://u:secret@h/x";
    for (to, config) in [
        (name, String::new()),
        (name, format!("[remote \"{name}\"]\nurl = a\nmirror\n")),
        (name, format!("[remote \"{name}\"]\nurl = a\nvcs = x\n")),
        (
            "https://u:secret@h/x.a",
            format!("[remotes \"{name}\"]\na = origin\n"),
        ),
        ("origin", "[http]\nlowSpeedLimit = secret\n".into()),
        ("origin", format!("[url \"{name}\"]\ninsteadOf\n")),
        ("origin", format!("[http]\nfollowRedirects = {name}\n")),
    ] {
        cases.push((to.into(), format!("{ORIGIN}{config}")));
    }
    for (to, config) in cases {
        let f = Fixture::new(Format::Sha1);
        f.configure(&config);
        let failure = f.push(&to).expect_err(&config);
        assert!(
            failure.destinations.is_empty(),
            "{to} {config}: {failure:?}"
        );
        let mut text = format!("{failure:?}");
        let mut source: Option<&dyn std::error::Error> = Some(&failure);
        while let Some(error) = source {
            text.push_str(&format!("\n{error}"));
            source = error.source();
        }
        assert!(!text.contains("cret"), "{to} {config}: {text}");
    }
}

/// Settings on which git fails as it reads them, whichever remote they belong to.
#[test]
fn settings_that_git_fails_on_are_refused() {
    let mut unsupported: Vec<String> = [
        "[url \"a\"]\ninsteadOf",
        "[url \"a\"]\npushInsteadOf",
        "[remote]\npushDefault",
        "[branch \"b\"]\nremote",
        "[branch \"b\"]\npushRemote",
        "[branch \"b\"]\nmerge",
        "[branch \"\"]\ndescription = x",
        "[remote \"other\"]\nfetch = a..b",
        "[remote \"other\"]\nfetch = refs/heads/*",
        "[remote \"other\"]\nfetch = refs/heads/*:refs/x",
        "[remote \"other\"]\nfetch = ^a:b",
        "[remote \"other\"]\npush = a:",
    ]
    .map(str::to_owned)
    .into();
    for key in [
        "url",
        "pushurl",
        "push",
        "fetch",
        "receivepack",
        "uploadpack",
        "followRemoteHEAD",
        "proxy",
        "proxyAuthMethod",
        "vcs",
        "serverOption",
        "negotiationRestrict",
        "negotiationInclude",
        "mirror = maybe",
        "skipDefaultUpdate = maybe",
        "skipFetchAll = maybe",
        "prune = maybe",
        "pruneTags = maybe",
    ] {
        unsupported.push(format!("[remote \"other\"]\n{key}"));
    }
    let configure: Vec<String> = [
        "[http]\nfollowRedirects = maybe",
        "[http]\nextraHeader",
        "[http]\nretryStatusCodes",
        "[protocol \"http\"]\nallow = bogus",
        "[protocol \"http\"]\nallow",
    ]
    .map(str::to_owned)
    .into();
    let f = Fixture::new(Format::Sha1);
    let before = f.state();
    for (is_unsupported, texts) in [(true, unsupported), (false, configure)] {
        for text in texts {
            for to in ["origin", "url {base}/srv.git"] {
                let config = format!("{ORIGIN}{text}\n");
                for driver in [&GitCli as &dyn Driver, &Gitperoxide] {
                    let (results, state) = f.run(driver, &config, &f.request(to));
                    let context = format!("{} {to} {text:?}", driver.name());
                    assert_eq!(results, [[failed()]], "{context}");
                    assert_eq!(state, before, "{context}");
                }
                let original = std::fs::read(f.config_path()).expect("read the configuration");
                f.configure(&config);
                let failure = f.push(to).expect_err("the push is refused");
                std::fs::write(f.config_path(), original).expect("restore the configuration");
                assert!(failure.destinations.is_empty(), "{to} {text:?}");
                assert!(
                    match *failure.error {
                        push::Error::Unsupported(_) => is_unsupported,
                        push::Error::Configure(_) => !is_unsupported,
                        _ => false,
                    },
                    "{to} {text:?}: {failure:?}"
                );
            }
        }
    }

    check(
        "settings git reads",
        "origin",
        &format!(
            "[remote \"origin\"]\nurl = {{base}}/zz.git\nurl =\n{ORIGIN}tagOpt = bogus\nprune\n\
             [remote \"/x\"]\nurl\n[http]\nfollowRedirects\nextraHeader =\n"
        ),
        |_| {},
        &[PushResult::Ok],
        [true, false],
        true,
    );
}

/// git refuses to work in a repository owned by another user unless `safe.directory` lists it.
#[test]
fn repositories_without_full_trust_are_refused() {
    let f = Fixture::new(Format::Sha1);
    f.configure(ORIGIN);
    let options = gix::open::Options::isolated().with_enforced_trust(gix::sec::Trust::Reduced);
    let repo = gix::open_opts(&f.client, options).expect("open repository");
    let failure = push::prepare(&repo, "origin".into())
        .update(f.update(&f.c2, MAIN))
        .execute(&mut gix::progress::Discard, &AtomicBool::new(false))
        .expect_err("the repository is not trusted");
    assert!(matches!(*failure.error, push::Error::Unsupported(_)));
    assert!(f.server.requests().is_empty());
}

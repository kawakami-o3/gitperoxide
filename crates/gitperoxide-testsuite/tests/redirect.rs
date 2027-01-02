//! Redirect scenarios: pushes to remotes that redirect, compared between the git CLI and
//! gitperoxide.
//!
//! Every gitperoxide push is also checked for the property the redirect rules exist for: no
//! request to a host or port other than the push URL's carries credentials.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gitperoxide::gix;
use gitperoxide::push;
use gitperoxide_testsuite::driver::{
    Driver, Expect, GitCli, Gitperoxide, PushRequest, PushResult, Remote, UpdateSpec,
    run_gitperoxide,
};
use gitperoxide_testsuite::git::{self, Format};
use gitperoxide_testsuite::server::{Auth, Redirect, Server};
use gitperoxide_testsuite::tls::{self, TestCa};

const MAIN: &str = "refs/heads/main";
const TOKEN: &str = "tok";

/// The servers of a fixture. All serve the same repositories.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Host {
    /// The TLS server, as `127.0.0.1`.
    Main,
    /// The TLS server, as `localhost`: another host.
    MainByName,
    /// A second TLS server: another port.
    Second,
    /// A plain HTTP server.
    Plain,
}

/// A client repository with a remote `origin` on one of the servers.
///
/// The servers' `srv.git` has `main` at `c1`; the client's `main` is at `c2`, a child of `c1`.
struct Fixture {
    dir: tempfile::TempDir,
    main: Server,
    second: Server,
    plain: Server,
    ca: TestCa,
    client: PathBuf,
    srv: PathBuf,
    c2: String,
    origin: Host,
}

impl Fixture {
    /// Set `origin` to `path` on `origin`, after `setup` configured the servers.
    fn new(format: Format, origin: Host, path: &str, setup: &dyn Fn(&Fixture)) -> Fixture {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let client = dir.path().join("client");
        let root = dir.path().join("root");
        let srv = root.join("srv.git");
        git::init(&client, format, false);
        git::init(&srv, format, true);
        git::commit(&client, "a", "a\n", "c1");
        git::run(&client, &["push", "--quiet", p(&srv), "main"]);
        let c2 = git::commit(&client, "b", "b\n", "c2");

        let ca = TestCa::new(dir.path());
        let fixture = Fixture {
            main: Server::start_tls(&root, &ca),
            second: Server::start_tls(&root, &ca),
            plain: Server::start(&root),
            dir,
            ca,
            client,
            srv,
            c2,
            origin,
        };
        setup(&fixture);
        let url = fixture.url(origin, path);
        git::run(&fixture.client, &["remote", "add", "origin", &url]);
        fixture.helper(&["username=tok", "password="]);
        fixture
    }

    fn server(&self, host: Host) -> &Server {
        match host {
            Host::Main | Host::MainByName => &self.main,
            Host::Second => &self.second,
            Host::Plain => &self.plain,
        }
    }

    /// The URL of `path` on `host`, like `https://localhost:1234/srv.git`.
    fn url(&self, host: Host, path: &str) -> String {
        let (scheme, name) = match host {
            Host::Main | Host::Second => ("https", "127.0.0.1"),
            Host::MainByName => ("https", "localhost"),
            Host::Plain => ("http", "127.0.0.1"),
        };
        format!("{scheme}://{name}:{}/{path}", self.server(host).port())
    }

    /// The host as a `Host` header names it.
    fn authority(&self, host: Host) -> String {
        let url = self.url(host, "");
        url.split("://")
            .nth(1)
            .unwrap_or_default()
            .trim_end_matches('/')
            .to_owned()
    }

    /// Redirect `prefix` on `from` to `path` on `to`.
    fn redirect(&self, from: Host, prefix: &str, status: u16, to: Host, path: &str) {
        self.server(from).redirect(
            prefix,
            Redirect {
                status,
                to: self.url(to, path),
                exact: false,
                methods: Vec::new(),
            },
        );
    }

    fn token(&self, host: Host, prefix: &str) {
        self.server(host)
            .require_auth(prefix, Auth::Token(TOKEN.into()));
    }

    fn config(&self, key: &str, value: &str) {
        git::run(&self.client, &["config", key, value]);
    }

    fn helper_log(&self) -> PathBuf {
        self.dir.path().join("helper.log")
    }

    /// Configure a credential helper that answers `get` with `lines` and logs each action with
    /// the host it was asked about.
    fn helper(&self, lines: &[&str]) {
        let script = self.dir.path().join("helper.sh");
        let mut text = format!(
            "#!/bin/sh\nhost=$(sed -n 's/^host=//p')\necho \"$1 $host\" >> '{}'\nif [ \"$1\" = get ]; then\n",
            git::shell_path(&self.helper_log())
        );
        for line in lines {
            text.push_str(&format!("  echo '{line}'\n"));
        }
        text.push_str("  :\nfi\n");
        std::fs::write(&script, text).expect("write helper");
        make_executable(&script);
        self.config("credential.helper", &git::credential_helper(&script));
    }

    fn request(&self) -> PushRequest {
        let mut request = PushRequest::new(
            Remote::Named("origin".into()),
            vec![UpdateSpec::new(&self.c2, MAIN, Expect::FastForward)],
        );
        request.ca_file = Some(self.ca.ca_file().to_owned());
        request
    }

    /// Name a `Host` header by the server and name it reached.
    fn label(&self, server: Host, host_header: &str) -> Host {
        if server == Host::Main && host_header.starts_with("localhost") {
            Host::MainByName
        } else {
            server
        }
    }

    fn state(&self) -> State {
        let log = std::fs::read_to_string(self.helper_log()).unwrap_or_default();
        let mut requests = Vec::new();
        for server in [Host::Main, Host::Second, Host::Plain] {
            for request in self.server(server).requests() {
                requests.push(Seen {
                    method: request.method,
                    path: request.path,
                    host: self.label(server, &request.host),
                    // After a redirect to another server, gix sends the header without a value.
                    scheme: request
                        .authorization
                        .filter(|value| !value.is_empty())
                        .map(|value| value.split(' ').next().unwrap_or_default().to_owned()),
                });
            }
        }
        State {
            pushed: git::rev_parse(&self.srv, MAIN).as_deref() == Some(self.c2.as_str()),
            helper_log: log
                .lines()
                .map(|line| {
                    // Name the host as `Host` does, since ports differ between fixtures.
                    let (action, host) = line.split_once(' ').unwrap_or((line, ""));
                    let host = [Host::Main, Host::MainByName, Host::Second, Host::Plain]
                        .into_iter()
                        .find(|h| self.authority(*h) == host)
                        .map_or_else(|| host.to_owned(), |h| format!("{h:?}"));
                    format!("{action} {host}")
                })
                .collect(),
            requests,
        }
    }
}

/// What the scenarios compare between implementations.
#[derive(Debug, Clone, PartialEq, Eq)]
struct State {
    /// The server's `main` is now `c2`.
    pushed: bool,
    /// The actions the credential helper was called with, and the host, in order.
    helper_log: Vec<String>,
    /// The requests, by server and in order for each server.
    requests: Vec<Seen>,
}

impl State {
    fn posts(&self) -> usize {
        self.requests.iter().filter(|r| r.method == "POST").count()
    }

    fn with_credentials(&self) -> Vec<&Seen> {
        self.requests
            .iter()
            .filter(|r| r.scheme.is_some())
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    method: String,
    path: String,
    host: Host,
    /// The scheme of the `Authorization` header, like `Basic`, if there was one.
    scheme: Option<String>,
}

fn p(path: &Path) -> &str {
    path.to_str().expect("temporary paths are UTF-8")
}

#[cfg(unix)]
fn make_executable(script: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(script, std::fs::Permissions::from_mode(0o755))
        .expect("make helper executable");
}

#[cfg(not(unix))]
fn make_executable(_script: &Path) {}

/// The result without its message, for comparison.
fn kind(result: &PushResult) -> PushResult {
    match result {
        PushResult::Error(_) => PushResult::Error(String::new()),
        PushResult::AuthenticationError(_) => PushResult::AuthenticationError(String::new()),
        other => other.clone(),
    }
}

const ERROR: PushResult = PushResult::Error(String::new());

fn auth_error() -> PushResult {
    PushResult::AuthenticationError(String::new())
}

/// How to build the fixture of a scenario.
struct Case<'a> {
    origin: Host,
    path: &'a str,
    setup: &'a dyn Fn(&Fixture),
}

impl Case<'_> {
    fn fixture(&self, format: Format) -> Fixture {
        Fixture::new(format, self.origin, self.path, self.setup)
    }

    /// Push with `driver` on a fresh fixture.
    fn run(&self, driver: &dyn Driver, format: Format) -> (PushResult, State) {
        let fixture = self.fixture(format);
        let report = driver.push_all(&fixture.client, &fixture.request());
        let result = kind(&report.single().pop().expect("one result"));
        let state = fixture.state();
        if driver.name() == "gitperoxide" {
            assert_credentials_stay(&fixture, &state, format);
        }
        (result, state)
    }

    /// Push with gitperoxide on a fresh fixture and return its own error.
    fn gitperoxide_error(&self, format: Format) -> (push::Failure, State) {
        let fixture = self.fixture(format);
        let err = push_with(&fixture, |prepare| prepare.with_credential_helpers())
            .expect_err("the push fails");
        let state = fixture.state();
        assert_credentials_stay(&fixture, &state, format);
        (err, state)
    }

    /// Push with both drivers and check that the results and states agree.
    fn compare(&self, format: Format) -> (PushResult, State) {
        let git = self.run(&GitCli, format);
        let ours = self.run(&Gitperoxide, format);
        assert_eq!(git, ours, "{format:?}: git and gitperoxide disagree");
        ours
    }
}

/// No request to a host other than the push URL's carried credentials.
fn assert_credentials_stay(fixture: &Fixture, state: &State, format: Format) {
    for request in state.with_credentials() {
        assert_eq!(
            request.host, fixture.origin,
            "{format:?}: credentials sent to another host: {state:#?}"
        );
    }
}

fn push_with(
    fixture: &Fixture,
    configure: impl FnOnce(push::Prepare<'_>) -> push::Prepare<'_>,
) -> Result<push::Outcome, push::Failure> {
    let ca_file = fixture.ca.ca_file().to_owned();
    run_gitperoxide(
        &fixture.client,
        &Remote::Named("origin".into()),
        vec![push::Update {
            local: Some(gix::ObjectId::from_hex(fixture.c2.as_bytes()).expect("valid id")),
            remote_ref: MAIN.try_into().expect("valid ref name"),
            expect: push::Expect::FastForward,
        }],
        |prepare| configure(prepare.with_http_client(tls::client_trusting(&ca_file))),
        &mut gix::progress::Discard,
    )
}

fn seen(method: &str, path: &str, host: Host, scheme: Option<&str>) -> Seen {
    Seen {
        method: method.into(),
        path: path.into(),
        host,
        scheme: scheme.map(str::to_owned),
    }
}

fn log(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|l| (*l).to_owned()).collect()
}

#[test]
fn redirects_of_the_first_request_are_followed() {
    for format in Format::ALL {
        for status in [301, 302, 307, 308] {
            let (result, state) = Case {
                origin: Host::Main,
                path: "old.git",
                setup: &|f| f.redirect(Host::Main, "old.git", status, Host::Main, "srv.git"),
            }
            .compare(format);
            assert_eq!(result, PushResult::Ok, "{format:?} {status}");
            assert_eq!(
                state.requests,
                [
                    seen("GET", "/old.git/info/refs", Host::Main, None),
                    seen("GET", "/srv.git/info/refs", Host::Main, None),
                    seen("POST", "/srv.git/git-receive-pack", Host::Main, None),
                ],
                "{format:?} {status}"
            );
        }
        for to in [Host::MainByName, Host::Second] {
            let (result, state) = Case {
                origin: Host::Main,
                path: "old.git",
                setup: &|f| f.redirect(Host::Main, "old.git", 302, to, "srv.git"),
            }
            .compare(format);
            assert_eq!(result, PushResult::Ok, "{format:?} {to:?}");
            // Requests are listed by server, so look at the POST rather than the last one.
            let posts: Vec<Host> = state
                .requests
                .iter()
                .filter(|r| r.method == "POST")
                .map(|r| r.host)
                .collect();
            assert_eq!(posts, [to], "{format:?}");
        }
    }
}

#[test]
fn relative_locations_and_chains_are_followed() {
    for format in Format::ALL {
        let (result, _) = Case {
            origin: Host::Main,
            path: "old.git",
            setup: &|f| {
                f.main.redirect(
                    "old.git",
                    Redirect {
                        status: 302,
                        to: "/srv.git/info/refs?service=git-receive-pack".into(),
                        exact: true,
                        methods: Vec::new(),
                    },
                )
            },
        }
        .compare(format);
        assert_eq!(result, PushResult::Ok, "{format:?}");

        let (result, state) = Case {
            origin: Host::Main,
            path: "a.git",
            setup: &|f| {
                f.redirect(Host::Main, "a.git", 302, Host::Main, "old.git");
                f.redirect(Host::Main, "old.git", 301, Host::Main, "srv.git");
            },
        }
        .compare(format);
        assert_eq!(result, PushResult::Ok, "{format:?}");
        assert_eq!(state.requests.len(), 4, "{format:?}");
    }
}

#[test]
fn credentials_for_a_new_path_on_the_same_host() {
    for format in Format::ALL {
        let (result, state) = Case {
            origin: Host::Main,
            path: "old.git",
            setup: &|f| {
                f.token(Host::Main, "srv.git");
                f.redirect(Host::Main, "old.git", 302, Host::Main, "srv.git");
            },
        }
        .compare(format);
        assert_eq!(result, PushResult::Ok, "{format:?}");
        assert_eq!(
            state.helper_log,
            log(&["get Main", "store Main"]),
            "{format:?}"
        );
        assert_eq!(
            state.requests,
            [
                seen("GET", "/old.git/info/refs", Host::Main, None),
                seen("GET", "/srv.git/info/refs", Host::Main, None),
                seen("GET", "/srv.git/info/refs", Host::Main, Some("Basic")),
                seen(
                    "POST",
                    "/srv.git/git-receive-pack",
                    Host::Main,
                    Some("Basic")
                ),
            ],
            "{format:?}"
        );
    }
}

/// git asks the helper about the new location and sends what it answers there; gitperoxide does
/// not ask, so that a callback that returns a token without looking at the URL cannot leak it.
#[test]
fn credentials_are_not_requested_for_another_host_or_port() {
    for format in Format::ALL {
        for to in [Host::MainByName, Host::Second] {
            let case = Case {
                origin: Host::Main,
                path: "old.git",
                setup: &|f| {
                    f.token(to, "srv.git");
                    f.redirect(Host::Main, "old.git", 302, to, "srv.git");
                },
            };
            let git = case.run(&GitCli, format);
            assert_eq!(
                git.0,
                PushResult::Ok,
                "{format:?} {to:?}: git asks and pushes"
            );
            assert_eq!(
                git.1.helper_log,
                [format!("get {to:?}"), format!("store {to:?}")],
                "{format:?}"
            );

            let (result, state) = case.run(&Gitperoxide, format);
            assert_eq!(result, auth_error(), "{format:?} {to:?}");
            assert!(state.helper_log.is_empty(), "{format:?}: {state:#?}");
            assert!(
                state.with_credentials().is_empty(),
                "{format:?}: {state:#?}"
            );
            assert_eq!(state.posts(), 0, "{format:?}");
        }
    }
}

#[test]
fn credentials_are_not_requested_after_an_upgrade_to_another_port() {
    for format in Format::ALL {
        let case = Case {
            origin: Host::Plain,
            path: "old.git",
            setup: &|f| {
                f.token(Host::Main, "srv.git");
                f.redirect(Host::Plain, "old.git", 302, Host::Main, "srv.git");
            },
        };
        let git = case.run(&GitCli, format);
        assert_eq!(git.0, PushResult::Ok, "{format:?}: git asks and pushes");

        let (result, state) = case.run(&Gitperoxide, format);
        assert_eq!(result, auth_error(), "{format:?}");
        assert!(state.helper_log.is_empty(), "{format:?}: {state:#?}");
        assert!(
            state.with_credentials().is_empty(),
            "{format:?}: {state:#?}"
        );
    }
}

#[test]
fn following_all_redirects_keeps_credentials_on_their_host() {
    for format in Format::ALL {
        // The authenticated request is redirected to another host, which needs no credentials.
        let case = Case {
            origin: Host::Main,
            path: "old.git",
            setup: &|f| {
                f.config("http.followRedirects", "true");
                f.token(Host::Main, "old.git");
                f.redirect(Host::Main, "old.git", 302, Host::MainByName, "srv.git");
            },
        };
        let git = case.run(&GitCli, format);
        let ours = case.run(&Gitperoxide, format);
        assert_eq!(ours.0, PushResult::Ok, "{format:?}");
        assert_eq!(git.0, ours.0, "{format:?}");
        assert_eq!(git.1.pushed, ours.1.pushed, "{format:?}");
        assert_eq!(git.1.helper_log, ours.1.helper_log, "{format:?}");
        assert_eq!(
            ours.1.helper_log,
            log(&["get Main", "store Main"]),
            "{format:?}"
        );
        assert_eq!(
            ours.1.requests,
            [
                seen("GET", "/old.git/info/refs", Host::Main, None),
                seen("GET", "/old.git/info/refs", Host::Main, Some("Basic")),
                seen("GET", "/srv.git/info/refs", Host::MainByName, None),
                seen("POST", "/srv.git/git-receive-pack", Host::MainByName, None),
            ],
            "{format:?}"
        );

        // The other host needs credentials too: both fail and erase the first host's.
        let (result, state) = Case {
            origin: Host::Main,
            path: "old.git",
            setup: &|f| {
                f.config("http.followRedirects", "true");
                f.token(Host::Main, "old.git");
                f.token(Host::Main, "srv.git");
                f.redirect(Host::Main, "old.git", 302, Host::MainByName, "srv.git");
            },
        }
        .compare(format);
        assert_eq!(result, auth_error(), "{format:?}");
        assert_eq!(
            state.helper_log,
            log(&["get Main", "erase Main"]),
            "{format:?}"
        );

        // A new path on the same host that needs credentials too: they are sent there.
        let case = Case {
            origin: Host::Main,
            path: "old.git",
            setup: &|f| {
                f.config("http.followRedirects", "true");
                f.token(Host::Main, "old.git");
                f.token(Host::Main, "srv.git");
                f.redirect(Host::Main, "old.git", 301, Host::Main, "srv.git");
            },
        };
        let git = case.run(&GitCli, format);
        let ours = case.run(&Gitperoxide, format);
        assert_eq!(
            (&git.0, git.1.pushed),
            (&PushResult::Ok, true),
            "{format:?}"
        );
        assert_eq!(
            (&ours.0, ours.1.pushed),
            (&PushResult::Ok, true),
            "{format:?}"
        );
        assert_eq!(
            ours.1.requests.last(),
            Some(&seen(
                "POST",
                "/srv.git/git-receive-pack",
                Host::Main,
                Some("Basic")
            )),
            "{format:?}"
        );
    }
}

/// By default only the first request is redirected; after a 401, git follows the redirect of
/// the authenticated request but sends the POST to the old URL, gix does not follow it.
#[test]
fn redirects_after_authentication_are_not_followed_by_default() {
    for format in Format::ALL {
        let case = Case {
            origin: Host::Main,
            path: "old.git",
            setup: &|f| {
                f.token(Host::Main, "old.git");
                f.token(Host::Main, "srv.git");
                f.redirect(Host::Main, "old.git", 301, Host::Main, "srv.git");
            },
        };
        let git = case.run(&GitCli, format);
        assert_eq!((git.0, git.1.pushed), (ERROR, false), "{format:?}");

        let (err, state) = case.gitperoxide_error(format);
        assert!(
            matches!(*err.error, push::Error::Handshake(_)),
            "{format:?}: {err:?}"
        );
        assert!(!state.pushed, "{format:?}");
        assert_eq!(state.helper_log, log(&["get Main"]), "{format:?}");
        assert_eq!(state.posts(), 0, "{format:?}");
    }
}

#[test]
fn redirects_are_not_followed_when_disabled() {
    for format in Format::ALL {
        let (result, state) = Case {
            origin: Host::Main,
            path: "old.git",
            setup: &|f| {
                f.config("http.followRedirects", "false");
                f.redirect(Host::Main, "old.git", 302, Host::Main, "srv.git");
            },
        }
        .compare(format);
        assert_eq!(result, ERROR, "{format:?}");
        assert_eq!(state.requests.len(), 1, "{format:?}");
    }
}

#[test]
fn a_location_without_the_requested_tail_fails() {
    for format in Format::ALL {
        for to in [Host::Main, Host::MainByName] {
            let case = Case {
                origin: Host::Main,
                path: "old.git",
                setup: &|f| {
                    f.main.redirect(
                        "old.git",
                        Redirect {
                            status: 302,
                            to: f.url(to, "srv.git/info/refs?service=git-receive-pack&x=1"),
                            exact: true,
                            methods: Vec::new(),
                        },
                    )
                },
            };
            for driver in [&GitCli as &dyn Driver, &Gitperoxide] {
                let (result, state) = case.run(driver, format);
                assert_eq!((result, state.pushed), (ERROR, false), "{format:?} {to:?}");
                assert_eq!(state.posts(), 0, "{format:?} {to:?}");
            }
        }
    }
}

#[test]
fn redirected_posts_fail() {
    for format in Format::ALL {
        // By default, neither follows a redirect of the POST.
        let (result, state) = Case {
            origin: Host::Main,
            path: "srv.git",
            setup: &|f| {
                f.main.redirect(
                    "srv.git/git-receive-pack",
                    Redirect {
                        status: 307,
                        to: f.url(Host::Main, "other.git/git-receive-pack"),
                        exact: false,
                        methods: vec!["POST".into()],
                    },
                )
            },
        }
        .compare(format);
        assert_eq!((result, state.pushed), (ERROR, false), "{format:?}");

        // With all redirects followed, git sends the POST again; gix cannot resend its body.
        let (result, state) = Case {
            origin: Host::Main,
            path: "srv.git",
            setup: &|f| {
                f.config("http.followRedirects", "true");
                f.main.redirect(
                    "srv.git/git-receive-pack",
                    Redirect {
                        status: 307,
                        to: f.url(Host::Main, "other.git/git-receive-pack"),
                        exact: false,
                        methods: vec!["POST".into()],
                    },
                )
            },
        }
        .run(&Gitperoxide, format);
        assert_eq!((result, state.pushed), (ERROR, false), "{format:?}");
        assert_eq!(state.posts(), 1, "{format:?}");
    }
}

#[test]
fn a_downgrade_to_plain_http_is_not_followed() {
    for format in Format::ALL {
        let case = Case {
            origin: Host::Main,
            path: "old.git",
            setup: &|f| f.redirect(Host::Main, "old.git", 302, Host::Plain, "srv.git"),
        };
        let git = case.run(&GitCli, format);
        assert_eq!(git.0, PushResult::Ok, "{format:?}: git follows and pushes");

        let (err, state) = case.gitperoxide_error(format);
        assert!(
            matches!(*err.error, push::Error::Handshake(_)),
            "{format:?}: {err:?}"
        );
        assert!(
            state.requests.iter().all(|r| r.host != Host::Plain),
            "{format:?}: {state:#?}"
        );
    }
}

#[test]
fn extra_headers_stop_redirects() {
    for format in Format::ALL {
        let case = Case {
            origin: Host::Main,
            path: "old.git",
            setup: &|f| {
                f.config("http.extraHeader", "X-Test: 1");
                f.redirect(Host::Main, "old.git", 302, Host::Main, "srv.git");
            },
        };
        let git = case.run(&GitCli, format);
        assert_eq!(git.0, PushResult::Ok, "{format:?}: git follows and pushes");

        let (err, state) = case.gitperoxide_error(format);
        assert!(
            matches!(*err.error, push::Error::Handshake(_)),
            "{format:?}: {err:?}"
        );
        assert_eq!(state.requests.len(), 1, "{format:?}");
    }
}

/// A user name or password in the location would be sent as credentials nobody configured.
#[test]
fn credentials_in_a_redirect_location_are_not_supported() {
    for format in Format::ALL {
        for to in [Host::Main, Host::MainByName] {
            for target_needs_credentials in [false, true] {
                let case = Case {
                    origin: Host::Main,
                    path: "old.git",
                    setup: &|f| {
                        if target_needs_credentials {
                            f.token(Host::Main, "srv.git");
                        }
                        let url = f.url(to, "srv.git").replacen("://", "://u:p@", 1);
                        f.main.redirect(
                            "old.git",
                            Redirect {
                                status: 302,
                                to: url,
                                exact: false,
                                methods: Vec::new(),
                            },
                        );
                    },
                };
                let what = format!("{format:?} {to:?} {target_needs_credentials}");
                if !target_needs_credentials {
                    let git = case.run(&GitCli, format);
                    assert_eq!(git.0, PushResult::Ok, "{what}: git pushes");
                }
                let (err, state) = case.gitperoxide_error(format);
                assert!(
                    matches!(*err.error, push::Error::Unsupported(_)),
                    "{what}: {err:?}"
                );
                assert!(state.with_credentials().is_empty(), "{what}: {state:#?}");
                assert!(state.helper_log.is_empty(), "{what}");
                assert_eq!(state.posts(), 0, "{what}");
            }
        }
    }
}

type Calls = Rc<RefCell<Vec<String>>>;

/// A callback that records the URL of each `get` and answers it with the token.
fn recording(calls: &Calls) -> gix::remote::AuthenticateFn<'static> {
    use gix::credentials::helper::{Action, NextAction};
    let calls = Rc::clone(calls);
    Box::new(move |action| match action {
        Action::Get(context) => {
            calls.borrow_mut().push(format!(
                "get {}",
                context
                    .url
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default()
            ));
            Ok(Some(gix::credentials::protocol::Outcome {
                credentials: gix::sec::identity::Credentials::UsernamePassword {
                    username: TOKEN.into(),
                    password: String::new(),
                    oauth_refresh_token: None,
                },
                next: NextAction::from(context),
            }))
        }
        Action::Store(_) => {
            calls.borrow_mut().push("store".into());
            Ok(None)
        }
        Action::Erase(_) => {
            calls.borrow_mut().push("erase".into());
            Ok(None)
        }
    })
}

#[test]
fn callbacks_are_asked_about_the_new_location() {
    for format in Format::ALL {
        let fixture = Fixture::new(format, Host::Main, "old.git", &|f| {
            f.token(Host::Main, "srv.git");
            f.redirect(Host::Main, "old.git", 302, Host::Main, "srv.git");
        });
        let calls = Calls::default();
        push_with(&fixture, |p| p.with_credentials(recording(&calls))).expect("push succeeds");
        assert_credentials_stay(&fixture, &fixture.state(), format);
        assert_eq!(
            *calls.borrow(),
            [
                format!("get {}", fixture.url(Host::Main, "srv.git")),
                "store".into()
            ],
            "{format:?}"
        );

        let fixture = Fixture::new(format, Host::Main, "old.git", &|f| {
            f.token(Host::Main, "srv.git");
            f.redirect(Host::Main, "old.git", 302, Host::MainByName, "srv.git");
        });
        let calls = Calls::default();
        let err = push_with(&fixture, |p| p.with_credentials(recording(&calls)))
            .expect_err("credentials are not requested for another host");
        assert!(
            matches!(*err.error, push::Error::Authentication(_)),
            "{format:?}: {err:?}"
        );
        assert!(calls.borrow().is_empty(), "{format:?}");
        let state = fixture.state();
        assert_credentials_stay(&fixture, &state, format);
        assert!(state.with_credentials().is_empty(), "{format:?}");
    }
}

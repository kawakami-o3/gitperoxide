//! Credentials and redirects of fetches.
//!
//! Every fetch is checked for the property these rules exist for: no request to a host or port
//! other than that of the remote's URL carries credentials.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use gitperoxide::fetch::{Error, Outcome, Prepare};
use gitperoxide::gix;
use gitperoxide_testsuite::fetch::{Repo, fetch, git_fetch};
use gitperoxide_testsuite::git::{self, Format};
use gitperoxide_testsuite::server::{Auth, Redirect, Server};
use gitperoxide_testsuite::tls::{self, TestCa};

const TOKEN: &str = "tok";

/// Where requests go. All serve the same repositories.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Host {
    /// The TLS server, as `127.0.0.1`.
    Main,
    /// The TLS server, as `localhost`: another host.
    ByName,
    /// A second TLS server: another port.
    Second,
    /// A plain HTTP server.
    Plain,
}

/// A request: its method, host, path and the scheme of its `Authorization` header.
type Seen = (String, Host, String, Option<String>);

struct Fixture {
    dir: tempfile::TempDir,
    main: Server,
    second: Server,
    plain: Server,
    ca: TestCa,
    client: Repo,
    tip: String,
    origin: Host,
}

impl Fixture {
    /// An empty client whose `origin` is `path` on `origin`, after `setup` configured the servers.
    fn new(version: u8, origin: Host, path: &str, setup: &dyn Fn(&Fixture)) -> Fixture {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let root = dir.path().join("root");
        let srv = Repo::init(&root.join("srv.git"), Format::Sha1, true);
        let tip = srv.commit("refs/heads/main", "c1");
        let client = Repo::init(&dir.path().join("client"), Format::Sha1, false);
        let ca = TestCa::new(dir.path());
        let fixture = Fixture {
            main: Server::start_tls(&root, &ca),
            second: Server::start_tls(&root, &ca),
            plain: Server::start(&root),
            ca,
            client,
            tip,
            origin,
            dir,
        };
        fixture.client.configure(&format!(
            "[protocol]\nversion = {version}\n[remote \"origin\"]\nurl = {}\n\
             fetch = +refs/heads/*:refs/remotes/origin/*\n",
            fixture.url(origin, path)
        ));
        fixture.helper(&["username=tok", "password="]);
        setup(&fixture);
        fixture
    }

    fn server(&self, host: Host) -> &Server {
        match host {
            Host::Main | Host::ByName => &self.main,
            Host::Second => &self.second,
            Host::Plain => &self.plain,
        }
    }

    fn url(&self, host: Host, path: &str) -> String {
        let (scheme, name) = match host {
            Host::Main | Host::Second => ("https", "127.0.0.1"),
            Host::ByName => ("https", "localhost"),
            Host::Plain => ("http", "127.0.0.1"),
        };
        format!("{scheme}://{name}:{}/{path}", self.server(host).port())
    }

    fn token(&self, prefix: &str) {
        self.main.require_auth(prefix, Auth::Token(TOKEN.into()));
    }

    fn redirect(&self, from: Host, prefix: &str, status: u16, to: String, methods: &[&str]) {
        self.server(from).redirect(
            prefix,
            Redirect {
                status,
                to,
                exact: false,
                methods: methods.iter().map(|method| (*method).to_owned()).collect(),
            },
        );
    }

    fn config(&self, key: &str, value: &str) {
        self.client.git(&["config", key, value]);
    }

    fn helper_log_path(&self) -> PathBuf {
        self.dir.path().join("helper.log")
    }

    /// Configure a credential helper that answers `get` with `lines` and logs each action.
    fn helper(&self, lines: &[&str]) {
        let script = self.dir.path().join("helper.sh");
        let answer: String = lines
            .iter()
            .map(|line| format!("  echo '{line}'\n"))
            .collect();
        let text = format!(
            "#!/bin/sh\ncat > /dev/null\necho \"$1\" >> '{}'\n\
             if [ \"$1\" = get ]; then\n{answer}  :\nfi\n",
            git::shell_path(&self.helper_log_path())
        );
        std::fs::write(&script, text).expect("write helper");
        self.config("credential.helper", &git::credential_helper(&script));
    }

    fn helper_log(&self) -> Vec<String> {
        std::fs::read_to_string(self.helper_log_path())
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// The requests, by server, with repeated ones left out.
    fn requests(&self) -> Vec<Seen> {
        let mut seen: Vec<Seen> = Vec::new();
        for host in [Host::Main, Host::Second, Host::Plain] {
            for request in self.server(host).requests() {
                let by_name = host == Host::Main && request.host.starts_with("localhost");
                seen.push((
                    request.method,
                    if by_name { Host::ByName } else { host },
                    request.path,
                    // gix sends an empty header after a redirect to another server if the
                    // application configures the client.
                    request
                        .authorization
                        .filter(|value| !value.is_empty())
                        .map(|value| value.split(' ').next().unwrap_or_default().to_owned()),
                ));
            }
        }
        seen.dedup();
        seen
    }

    fn git(&self) -> bool {
        let ca = self.ca.ca_file().to_str().expect("UTF-8");
        self.client.git(&["config", "http.sslCAInfo", ca]);
        // Git for Windows uses schannel by default, which checks the revocation status of the test
        // CA and fails.
        if cfg!(windows) {
            self.config("http.sslBackend", "openssl");
        }
        git_fetch(&self.client.path, &[], "origin").0
    }

    /// Fetch with gitperoxide, after `configure`, and check where credentials went.
    fn own(&self, configure: impl FnOnce(Prepare<'_>) -> Prepare<'_>) -> Result<Outcome, Error> {
        let result = fetch(&self.client.path, "origin", |prepare| {
            configure(prepare.with_http_client(tls::client_trusting(self.ca.ca_file())))
        });
        for request in self.requests() {
            let (_, host, _, scheme) = &request;
            assert!(
                scheme.is_none() || (*host == self.origin && *host != Host::Plain),
                "credentials sent elsewhere: {request:?}"
            );
        }
        let fetched = git::rev_parse(&self.client.path, "refs/remotes/origin/main");
        assert_eq!(fetched.is_some(), result.is_ok(), "{result:?}");
        assert!(fetched.is_none_or(|tip| tip == self.tip));
        result
    }

    fn with_helpers(&self) -> Result<Outcome, Error> {
        self.own(|prepare| prepare.with_credential_helpers())
    }
}

/// What happens is the same with git.
fn compare(what: &str, origin: Host, path: &str, setup: &dyn Fn(&Fixture)) {
    for version in [2, 1] {
        let git = Fixture::new(version, origin, path, setup);
        let git_result = git.git();
        let own = Fixture::new(version, origin, path, setup);
        let own_result = own.with_helpers();
        assert_eq!(
            own_result.is_ok(),
            git_result,
            "{what} v{version}: {own_result:?}"
        );
        assert_eq!(own.requests(), git.requests(), "{what} v{version}");
        assert_eq!(own.helper_log(), git.helper_log(), "{what} v{version}");
    }
}

#[test]
fn credentials_are_sent_as_git_sends_them() {
    compare("none needed", Host::Main, "srv.git", &|_| {});
    compare("a token", Host::Main, "srv.git", &|f| f.token("srv.git"));
    compare("a wrong token", Host::Main, "srv.git", &|f| {
        f.token("srv.git");
        f.helper(&["username=other", "password="]);
    });
    compare("a password", Host::Main, "srv.git", &|f| {
        f.main.require_auth(
            "srv.git",
            Auth::Basic {
                user: "alice".into(),
                password: "secret".into(),
            },
        );
        f.helper(&["username=alice", "password=secret"]);
    });
    compare("forbidden", Host::Main, "srv.git", &|f| {
        f.main
            .require_auth("srv.git", Auth::Forbidden(TOKEN.into()));
    });
}

#[test]
fn redirects_are_followed_as_git_follows_them() {
    for status in [301, 302, 307, 308] {
        compare("a new path", Host::Main, "old.git", &|f| {
            f.redirect(
                Host::Main,
                "old.git",
                status,
                f.url(Host::Main, "srv.git"),
                &[],
            );
        });
    }
    compare(
        "a new path that needs a token",
        Host::Main,
        "old.git",
        &|f| {
            f.token("srv.git");
            f.redirect(
                Host::Main,
                "old.git",
                301,
                f.url(Host::Main, "srv.git"),
                &[],
            );
        },
    );
    for to in [Host::ByName, Host::Second] {
        compare("another host", Host::Main, "old.git", &|f| {
            f.redirect(Host::Main, "old.git", 301, f.url(to, "srv.git"), &[]);
        });
    }
    compare("redirects turned off", Host::Main, "old.git", &|f| {
        f.config("http.followRedirects", "false");
        f.redirect(
            Host::Main,
            "old.git",
            301,
            f.url(Host::Main, "srv.git"),
            &[],
        );
    });
}

#[test]
fn redirects_to_plain_http_are_not_followed() {
    for version in [2, 1] {
        let f = Fixture::new(version, Host::Main, "old.git", &|f| {
            f.redirect(
                Host::Main,
                "old.git",
                302,
                f.url(Host::Plain, "srv.git"),
                &[],
            );
        });
        let err = f.with_helpers().expect_err("https is given up");
        assert!(matches!(err, Error::Handshake(_)), "{err:?}");
        assert!(f.plain.requests().is_empty());
    }
}

#[test]
fn extra_headers_stop_redirects() {
    for version in [2, 1] {
        let f = Fixture::new(version, Host::Main, "old.git", &|f| {
            f.config("http.extraHeader", "X-Test: 1");
            f.redirect(
                Host::Main,
                "old.git",
                302,
                f.url(Host::Main, "srv.git"),
                &[],
            );
        });
        let err = f.with_helpers().expect_err("it is not followed");
        assert!(matches!(err, Error::Handshake(_)), "{err:?}");
        assert_eq!(f.main.requests().len(), 1);
    }
}

#[test]
fn credentials_are_not_asked_for_where_a_redirect_leads() {
    for version in [2, 1] {
        for (origin, to) in [(Host::Main, Host::ByName), (Host::Plain, Host::Main)] {
            let f = Fixture::new(version, origin, "old.git", &|f| {
                f.token("srv.git");
                f.redirect(origin, "old.git", 302, f.url(to, "srv.git"), &[]);
            });
            let err = f.with_helpers().expect_err("another host or port");
            assert!(matches!(err, Error::Authentication(_)), "{err:?}");
            assert!(f.helper_log().is_empty());
        }
    }
}

#[test]
fn redirected_posts_reach_no_other_host() {
    for version in [2, 1] {
        for follow in [None, Some("true")] {
            for status in [302, 307, 308] {
                let f = Fixture::new(version, Host::Main, "srv.git", &|f| {
                    if let Some(follow) = follow {
                        f.config("http.followRedirects", follow);
                    }
                    f.token("srv.git");
                    let to = f.url(Host::Second, "srv.git/git-upload-pack");
                    f.redirect(Host::Main, "srv.git/git-upload-pack", status, to, &["POST"]);
                });
                let err = f.with_helpers().expect_err("the POST is redirected");
                assert!(matches!(err, Error::Transport(_)), "{err:?}");
                assert!(f.second.requests().is_empty());
            }
        }
    }
}

#[test]
fn redirects_after_authentication_are_not_followed() {
    for version in [2, 1] {
        for follow in ["initial", "true"] {
            let f = Fixture::new(version, Host::Main, "old.git", &|f| {
                f.config("http.followRedirects", follow);
                f.token("old.git");
                f.redirect(
                    Host::Main,
                    "old.git",
                    302,
                    f.url(Host::ByName, "srv.git"),
                    &[],
                );
            });
            let err = f.with_helpers().expect_err("it is not followed");
            assert!(matches!(err, Error::Handshake(_)), "{err:?}");
            assert!(f.requests().iter().all(|(_, host, ..)| *host == Host::Main));
        }
    }
}

#[test]
fn credentials_in_urls_are_refused() {
    for version in [2, 1] {
        for to in [Host::Main, Host::ByName] {
            let f = Fixture::new(version, Host::Main, "old.git", &|f| {
                let url = f.url(to, "srv.git").replacen("://", "://u:p@", 1);
                f.redirect(Host::Main, "old.git", 302, url, &[]);
            });
            let err = f.with_helpers().expect_err("it has credentials");
            assert!(matches!(err, Error::Unsupported(_)), "{err:?}");
            assert!(f.requests().iter().all(|(method, ..)| method != "POST"));
        }
        let f = Fixture::new(version, Host::Main, "srv.git", &|f| {
            let url = f.url(Host::Main, "srv.git").replacen("://", "://u:p@", 1);
            f.config("remote.origin.url", &url);
        });
        let err = f.with_helpers().expect_err("it has credentials");
        assert!(matches!(err, Error::Unsupported(_)), "{err:?}");
        assert!(f.requests().is_empty());
    }
}

#[test]
fn credentials_are_only_sent_if_the_caller_provides_them() {
    let setup = |f: &Fixture| f.token("srv.git");
    for version in [2, 1] {
        let f = Fixture::new(version, Host::Main, "srv.git", &setup);
        let err = f.own(|prepare| prepare).expect_err("no credentials");
        assert!(matches!(err, Error::Authentication(_)), "{err:?}");
        assert!(f.helper_log().is_empty(), "no helper is run");

        let calls = Arc::new(Mutex::new(Vec::new()));
        f.own(|prepare| prepare.with_credentials(recording(&calls)))
            .expect("fetched");
        let url = f.url(Host::Main, "srv.git");
        assert_eq!(
            *calls.lock().expect("calls"),
            [format!("get {url}"), "store".into()]
        );
        assert!(f.helper_log().is_empty());
    }
    let f = Fixture::new(2, Host::Plain, "srv.git", &|f| {
        f.plain.require_auth("srv.git", Auth::Token(TOKEN.into()));
    });
    let err = f.with_helpers().expect_err("plain http");
    assert!(matches!(err, Error::Authentication(_)), "{err:?}");
    assert!(f.helper_log().is_empty());
}

/// A callback that records its calls and answers with the token.
fn recording(calls: &Arc<Mutex<Vec<String>>>) -> gix::remote::AuthenticateFn<'static> {
    use gix::credentials::helper::{Action, NextAction};
    let calls = Arc::clone(calls);
    Box::new(move |action| {
        let mut calls = calls.lock().expect("calls");
        let Action::Get(context) = action else {
            calls.push(
                if matches!(action, Action::Store(_)) {
                    "store"
                } else {
                    "erase"
                }
                .into(),
            );
            return Ok(None);
        };
        let url = context.url.as_ref().map(ToString::to_string);
        calls.push(format!("get {}", url.unwrap_or_default()));
        Ok(Some(gix::credentials::protocol::Outcome {
            credentials: gix::sec::identity::Credentials::UsernamePassword {
                username: TOKEN.into(),
                password: String::new(),
                oauth_refresh_token: None,
            },
            next: NextAction::from(context),
        }))
    })
}

#[test]
fn untrusted_certificates_fail_before_any_request() {
    let f = Fixture::new(2, Host::Main, "srv.git", &|_| {});
    let result = fetch(&f.client.path, "origin", |prepare| prepare);
    assert!(matches!(result, Err(Error::Handshake(_))), "{result:?}");
    assert!(f.requests().is_empty());
}

#[test]
fn a_401_on_the_post_only_fails() {
    for version in [2, 1] {
        let f = Fixture::new(version, Host::Main, "srv.git", &|f| {
            f.main.require_auth(
                "srv.git",
                Auth::TokenOnPost {
                    token: TOKEN.into(),
                    read_body: true,
                },
            );
        });
        let err = f
            .with_helpers()
            .expect_err("gix does not ask for credentials there");
        assert!(
            matches!(err, Error::Authentication(_) | Error::Transport(_)),
            "{err:?}"
        );
    }
}

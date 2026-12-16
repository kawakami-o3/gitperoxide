//! Authentication and TLS scenarios: pushes to servers that require credentials, over HTTPS with
//! a CA made for the test, compared between the git CLI and gitperoxide.
//!
//! Both implementations get credentials from the same logging credential helper, configured in
//! the client repository, so the helper's log is compared too.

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
use gitperoxide_testsuite::server::{Auth, Server};
use gitperoxide_testsuite::tls::{self, TestCa};

const MAIN: &str = "refs/heads/main";
const TRACKING: &str = "refs/remotes/origin/main";
const TOKEN: &str = "tok";

/// A client repository with a remote `origin` on a server that may require credentials.
///
/// The server's `main` is at `c1`; the client's `main` is at `c2`, a child of `c1`. The
/// remote-tracking ref is at `c1`.
struct Fixture {
    dir: tempfile::TempDir,
    server: Server,
    ca: TestCa,
    tls: bool,
    client: PathBuf,
    srv: PathBuf,
    c2: String,
}

impl Fixture {
    fn new(format: Format, tls: bool, auth: Option<Auth>) -> Fixture {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let client = dir.path().join("client");
        let root = dir.path().join("root");
        let srv = root.join("srv.git");
        git::init(&client, format, false);
        git::init(&srv, format, true);
        git::commit(&client, "a", "a\n", "c1");
        git::run(&client, &["push", "--quiet", path(&srv), "main"]);
        git::run(
            &client,
            &["fetch", "--quiet", path(&srv), &format!("main:{TRACKING}")],
        );
        let c2 = git::commit(&client, "b", "b\n", "c2");

        let ca = TestCa::new(dir.path());
        let server = if tls {
            Server::start_tls(&root, &ca)
        } else {
            Server::start(&root)
        };
        if let Some(auth) = auth {
            server.require_auth("srv.git", auth);
        }
        git::run(
            &client,
            &["remote", "add", "origin", &server.url("srv.git")],
        );
        Fixture {
            dir,
            server,
            ca,
            tls,
            client,
            srv,
            c2,
        }
    }

    fn helper_log(&self) -> PathBuf {
        self.dir.path().join("helper.log")
    }

    /// Configure a credential helper that answers `get` with `lines` and logs each action.
    fn helper(&self, lines: &[&str]) {
        let script = self.dir.path().join("helper.sh");
        let mut text = format!(
            "#!/bin/sh\necho \"$1\" >> '{}'\ncat > /dev/null\nif [ \"$1\" = get ]; then\n",
            git::shell_path(&self.helper_log())
        );
        for line in lines {
            text.push_str(&format!("  echo '{line}'\n"));
        }
        // `:` keeps the branch valid when the helper answers nothing.
        text.push_str("  :\nfi\n");
        std::fs::write(&script, text).expect("write helper");
        make_executable(&script);
        git::run(
            &self.client,
            &[
                "config",
                "credential.helper",
                &git::credential_helper(&script),
            ],
        );
    }

    /// A push of `c2` to `main` of `remote`, trusting the test CA over TLS.
    fn request_to(&self, remote: Remote) -> PushRequest {
        let mut request = PushRequest::new(
            remote,
            vec![UpdateSpec::new(&self.c2, MAIN, Expect::FastForward)],
        );
        if self.tls {
            request.ca_file = Some(self.ca.ca_file().to_owned());
        }
        request
    }

    fn request(&self) -> PushRequest {
        self.request_to(Remote::Named("origin".into()))
    }

    fn state(&self) -> State {
        let log = std::fs::read_to_string(self.helper_log()).unwrap_or_default();
        let main = git::rev_parse(&self.srv, MAIN);
        State {
            pushed: main.as_deref() == Some(self.c2.as_str()),
            main,
            server_refs: git::refs(&self.srv),
            tracking: git::rev_parse(&self.client, TRACKING),
            helper_log: log.lines().map(str::to_owned).collect(),
            requests: self
                .server
                .requests()
                .into_iter()
                .map(|request| SeenRequest {
                    method: request.method,
                    endpoint: request
                        .path
                        .rsplit('/')
                        .next()
                        .unwrap_or_default()
                        .to_owned(),
                    scheme: request
                        .authorization
                        .map(|value| value.split(' ').next().unwrap_or_default().to_owned()),
                })
                .collect(),
        }
    }
}

/// What the scenarios compare between implementations.
#[derive(Debug, Clone, PartialEq, Eq)]
struct State {
    /// The server's `main` is now `c2`.
    pushed: bool,
    main: Option<String>,
    server_refs: String,
    tracking: Option<String>,
    /// The actions the credential helper was called with, in order.
    helper_log: Vec<String>,
    requests: Vec<SeenRequest>,
}

/// A request as the server saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SeenRequest {
    method: String,
    /// The last path segment, like `refs` (for `info/refs`) or `git-receive-pack`.
    endpoint: String,
    /// The scheme of the `Authorization` header, like `Basic`, if there was one.
    scheme: Option<String>,
}

fn path(p: &Path) -> &str {
    p.to_str().expect("temporary paths are UTF-8")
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

/// Run the push `setup` returns with `driver` on a fresh fixture, and return its result and state.
fn run(
    driver: &dyn Driver,
    format: Format,
    fixture: &dyn Fn(Format) -> Fixture,
    setup: &dyn Fn(&Fixture) -> PushRequest,
) -> (PushResult, State) {
    let fixture = fixture(format);
    let request = setup(&fixture);
    let report = driver.push_all(&fixture.client, &request);
    (report.single().pop().expect("one result"), fixture.state())
}

/// Run the push with both drivers and return the result and state, after checking that they
/// agree.
fn compare(
    format: Format,
    fixture: impl Fn(Format) -> Fixture,
    setup: impl Fn(&Fixture) -> PushRequest,
) -> (PushResult, State) {
    let git = run(&GitCli, format, &fixture, &setup);
    let ours = run(&Gitperoxide, format, &fixture, &setup);
    assert_eq!(
        (kind(&git.0), &git.1),
        (kind(&ours.0), &ours.1),
        "{format:?}: git and gitperoxide disagree:\n{git:#?}\n{ours:#?}"
    );
    (kind(&ours.0), ours.1)
}

fn get(endpoint: &str, scheme: Option<&str>) -> SeenRequest {
    seen("GET", endpoint, scheme)
}

fn post(scheme: Option<&str>) -> SeenRequest {
    seen("POST", "git-receive-pack", scheme)
}

fn seen(method: &str, endpoint: &str, scheme: Option<&str>) -> SeenRequest {
    SeenRequest {
        method: method.into(),
        endpoint: endpoint.into(),
        scheme: scheme.map(str::to_owned),
    }
}

fn log(actions: &[&str]) -> Vec<String> {
    actions.iter().map(|a| (*a).to_owned()).collect()
}

fn token_server(format: Format) -> Fixture {
    Fixture::new(format, true, Some(Auth::Token(TOKEN.into())))
}

fn token_helper() -> [&'static str; 2] {
    ["username=tok", "password="]
}

#[test]
fn https_push_without_authentication() {
    for format in Format::ALL {
        let (result, state) = compare(format, |f| Fixture::new(f, true, None), Fixture::request);
        assert_eq!(result, PushResult::Ok, "{format:?}");
        assert!(state.server_refs.contains("refs/heads/main"), "{format:?}");
        assert_eq!(
            state.requests,
            [get("refs", None), post(None)],
            "{format:?}"
        );
    }
}

#[test]
fn untrusted_certificate_fails_before_any_request() {
    for format in Format::ALL {
        let (result, state) = compare(
            format,
            |f| Fixture::new(f, true, None),
            |f| {
                let mut request = f.request();
                request.ca_file = None;
                request
            },
        );
        assert_eq!(result, PushResult::Error(String::new()), "{format:?}");
        assert!(state.requests.is_empty(), "{format:?}: {state:#?}");

        let fixture = Fixture::new(format, true, None);
        let err = run_gitperoxide(
            &fixture.client,
            &Remote::Named("origin".into()),
            vec![update(&fixture)],
            |prepare| prepare,
            &mut gix::progress::Discard,
        )
        .expect_err("the certificate is not trusted");
        assert!(
            matches!(*err.error, push::Error::Handshake(_)),
            "{format:?}: {err:?}"
        );
    }
}

#[test]
fn credentials_for_each_kind_of_server() {
    let cases: [(Auth, &[&str], &str); 3] = [
        (
            Auth::Token(TOKEN.into()),
            &["username=tok", "password="],
            "Basic",
        ),
        (
            Auth::Basic {
                user: "alice".into(),
                password: "secret".into(),
            },
            &["username=alice", "password=secret"],
            "Basic",
        ),
        (
            Auth::Bearer("sekrit".into()),
            &[
                "capability[]=authtype",
                "authtype=Bearer",
                "credential=sekrit",
            ],
            "Bearer",
        ),
    ];
    for format in Format::ALL {
        for (auth, answer, scheme) in &cases {
            let (result, state) = compare(
                format,
                |f| Fixture::new(f, true, Some(auth.clone())),
                |f| {
                    f.helper(answer);
                    f.request()
                },
            );
            assert_eq!(result, PushResult::Ok, "{format:?} {auth:?}");
            assert_eq!(
                state.helper_log,
                log(&["get", "store"]),
                "{format:?} {auth:?}"
            );
            assert_eq!(
                state.requests,
                [
                    get("refs", None),
                    get("refs", Some(scheme)),
                    post(Some(scheme))
                ],
                "{format:?} {auth:?}"
            );
            assert!(state.pushed, "{format:?} {auth:?}");
            assert_eq!(
                state.tracking.as_deref(),
                state.main.as_deref(),
                "{format:?} {auth:?}"
            );
        }
    }
}

#[test]
fn wrong_credentials_are_erased() {
    for format in Format::ALL {
        let (result, state) = compare(format, token_server, |f| {
            f.helper(&["username=wrong", "password="]);
            f.request()
        });
        assert_eq!(
            result,
            PushResult::AuthenticationError(String::new()),
            "{format:?}"
        );
        assert_eq!(state.helper_log, log(&["get", "erase"]), "{format:?}");
        assert_eq!(
            state.requests,
            [get("refs", None), get("refs", Some("Basic"))],
            "{format:?}"
        );
    }
}

#[test]
fn missing_or_incomplete_credentials_fail() {
    let answers: [Option<&[&str]>; 3] = [None, Some(&[]), Some(&["username=tok"])];
    for format in Format::ALL {
        for answer in answers {
            let (result, state) = compare(format, token_server, |f| {
                if let Some(answer) = answer {
                    f.helper(answer);
                }
                f.request()
            });
            assert_eq!(
                result,
                PushResult::AuthenticationError(String::new()),
                "{format:?} {answer:?}"
            );
            let expected = if answer.is_some() {
                log(&["get"])
            } else {
                log(&[])
            };
            assert_eq!(state.helper_log, expected, "{format:?} {answer:?}");
            assert_eq!(state.requests, [get("refs", None)], "{format:?} {answer:?}");
        }
    }
}

#[test]
fn credentials_in_the_url_are_not_supported() {
    for format in Format::ALL {
        for userinfo in ["tok@", "tok:x@"] {
            let fixture = token_server(format);
            let url = fixture
                .server
                .url("srv.git")
                .replace("://", &format!("://{userinfo}"));
            let ca_file = fixture.ca.ca_file().to_owned();
            let err = run_gitperoxide(
                &fixture.client,
                &Remote::Url(url),
                vec![update(&fixture)],
                |prepare| prepare.with_http_client(tls::client_trusting(&ca_file)),
                &mut gix::progress::Discard,
            )
            .expect_err("credentials in the URL are refused");
            assert!(
                matches!(*err.error, push::Error::Unsupported(_)),
                "{format:?} {userinfo}: {err:?}"
            );
            assert!(
                fixture.server.requests().is_empty(),
                "{format:?} {userinfo}"
            );
        }
    }
}

#[test]
fn forbidden_is_not_an_authentication_failure() {
    for format in Format::ALL {
        let (result, state) = compare(
            format,
            |f| Fixture::new(f, true, Some(Auth::Forbidden(TOKEN.into()))),
            |f| {
                f.helper(&token_helper());
                f.request()
            },
        );
        assert_eq!(result, PushResult::Error(String::new()), "{format:?}");
        assert_eq!(state.helper_log, log(&["get"]), "{format:?}");

        let fixture = Fixture::new(format, true, Some(Auth::Forbidden(TOKEN.into())));
        fixture.helper(&token_helper());
        let err = push_with(&fixture, |p| p.with_credential_helpers())
            .expect_err("the remote forbids the push");
        assert!(
            matches!(*err.error, push::Error::Handshake(_)),
            "{format:?}: {err:?}"
        );
    }
}

#[test]
fn credentials_are_not_sent_over_plain_http() {
    for format in Format::ALL {
        let fixture = |f| Fixture::new(f, false, Some(Auth::Token(TOKEN.into())));
        let setup = |f: &Fixture| {
            f.helper(&token_helper());
            f.request()
        };
        let (result, state) = run(&Gitperoxide, format, &fixture, &setup);
        assert_eq!(
            kind(&result),
            PushResult::AuthenticationError(String::new()),
            "{format:?}"
        );
        assert!(state.helper_log.is_empty(), "{format:?}");
        assert_eq!(state.requests, [get("refs", None)], "{format:?}");
        assert!(!state.pushed, "{format:?}");

        // git sends them, which is the difference this scenario records.
        let (result, state) = run(&GitCli, format, &fixture, &setup);
        assert_eq!(result, PushResult::Ok, "{format:?}");
        assert_eq!(state.helper_log, log(&["get", "store"]), "{format:?}");
    }
}

#[test]
fn credentials_asked_for_only_on_the_post_request() {
    for format in Format::ALL {
        for read_body in [true, false] {
            let fixture = |f| {
                Fixture::new(
                    f,
                    true,
                    Some(Auth::TokenOnPost {
                        token: TOKEN.into(),
                        read_body,
                    }),
                )
            };
            let setup = |f: &Fixture| {
                f.helper(&token_helper());
                f.request()
            };
            let before = {
                let f = fixture(format);
                git::refs(&f.srv)
            };
            let (result, state) = run(&Gitperoxide, format, &fixture, &setup);
            if read_body {
                assert_eq!(
                    kind(&result),
                    PushResult::AuthenticationError(String::new()),
                    "{format:?}: {result:?}"
                );
            } else {
                assert!(
                    matches!(
                        result,
                        PushResult::Error(_) | PushResult::AuthenticationError(_)
                    ),
                    "{format:?}: {result:?}"
                );
            }
            assert_eq!(
                state.server_refs, before,
                "{format:?} read_body={read_body}"
            );
            assert!(!state.pushed, "{format:?}: {result:?}");
            assert!(state.helper_log.is_empty(), "{format:?}");

            if read_body {
                // git asks for credentials on the 401 to the POST request and sends it again.
                let (result, state) = run(&GitCli, format, &fixture, &setup);
                assert_eq!(result, PushResult::Ok, "{format:?}");
                assert_eq!(state.helper_log, log(&["get", "store"]), "{format:?}");
            }
        }
    }
}

/// Run a push of `c2` to a token server with gitperoxide, with `configure` setting the
/// credentials, and return the result.
fn push_with(
    fixture: &Fixture,
    configure: impl FnOnce(push::Prepare<'_>) -> push::Prepare<'_>,
) -> Result<push::Outcome, push::Failure> {
    let ca_file = fixture.ca.ca_file().to_owned();
    let tls = fixture.tls;
    run_gitperoxide(
        &fixture.client,
        &Remote::Named("origin".into()),
        vec![update(fixture)],
        |prepare| {
            let prepare = if tls {
                prepare.with_http_client(tls::client_trusting(&ca_file))
            } else {
                prepare
            };
            configure(prepare)
        },
        &mut gix::progress::Discard,
    )
}

/// The update of `main` to `c2`.
fn update(fixture: &Fixture) -> push::Update {
    push::Update {
        local: Some(gix::ObjectId::from_hex(fixture.c2.as_bytes()).expect("valid id")),
        remote_ref: MAIN.try_into().expect("valid ref name"),
        expect: push::Expect::FastForward,
    }
}

type Calls = Rc<RefCell<Vec<String>>>;

/// A callback that records each action and answers `get` with `answer`.
fn recording(
    calls: &Calls,
    answer: impl Fn() -> gix::Result<Option<gix::sec::identity::Credentials>> + 'static,
    store_and_erase: impl Fn() -> gix::Result<()> + 'static,
) -> gix::remote::AuthenticateFn<'static> {
    use gix::credentials::helper::{Action, NextAction};
    let calls = Rc::clone(calls);
    Box::new(move |action| match action {
        Action::Get(context) => {
            let authtype = context
                .capability
                .contains(&gix::credentials::protocol::Capability::Authtype);
            calls.borrow_mut().push(format!(
                "get url={} authtype={authtype} www-authenticate={:?}",
                context
                    .url
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default(),
                context
                    .www_authenticate
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            ));
            Ok(
                answer()?.map(|credentials| gix::credentials::protocol::Outcome {
                    credentials,
                    next: NextAction::from(context),
                }),
            )
        }
        Action::Store(_) => {
            calls.borrow_mut().push("store".into());
            store_and_erase().map(|()| None)
        }
        Action::Erase(_) => {
            calls.borrow_mut().push("erase".into());
            store_and_erase().map(|()| None)
        }
    })
}

fn basic(username: &str) -> gix::sec::identity::Credentials {
    gix::sec::identity::Credentials::UsernamePassword {
        username: username.into(),
        password: String::new(),
        oauth_refresh_token: None,
    }
}

fn failure() -> gix::Error {
    gix::error::message("the callback failed").validation_error()
}

/// With several push URLs, the callback is asked for each with that URL, and each server gets only
/// the credentials returned for it.
#[test]
fn callbacks_are_asked_for_each_push_url() {
    for format in Format::ALL {
        let fixture = token_server(format);
        let root = fixture.dir.path().join("root2");
        let srv = root.join("srv.git");
        git::init(&srv, format, true);
        let second = Server::start_tls(&root, &fixture.ca);
        second.require_auth("srv.git", Auth::Token("tok2".into()));
        let plain = Server::start(&root);
        plain.require_auth("srv.git", Auth::Token("tok3".into()));
        let urls = [&fixture.server, &second, &plain].map(|server| server.url("srv.git"));
        for url in &urls {
            let key = "remote.origin.pushurl";
            git::run(&fixture.client, &["config", "--add", key, url]);
        }

        let asked = Calls::default();
        let callback: gix::remote::AuthenticateFn<'static> = {
            let asked = Rc::clone(&asked);
            let first = urls[0].clone();
            Box::new(move |action| {
                use gix::credentials::helper::{Action, NextAction};
                let Action::Get(context) = action else {
                    return Ok(None);
                };
                let url = context.url.clone().unwrap_or_default().to_string();
                let token = if url == first { TOKEN } else { "tok2" };
                asked.borrow_mut().push(url);
                Ok(Some(gix::credentials::protocol::Outcome {
                    credentials: basic(token),
                    next: NextAction::from(context),
                }))
            })
        };
        let failure = push_with(&fixture, |p| p.with_credentials(callback))
            .expect_err("no credentials are sent over plain http");
        assert!(
            matches!(*failure.error, push::Error::Authentication(_)),
            "{format:?}: {failure:?}"
        );
        assert_eq!(*asked.borrow(), urls[..2], "{format:?}");
        assert_eq!(failure.destinations.len(), 3, "{format:?}");
        for destination in &failure.destinations[..2] {
            assert_eq!(
                destination.updates[0].status,
                push::Status::Ok,
                "{format:?}"
            );
        }
        let sent = |server: &Server| {
            let mut sent: Vec<String> = server
                .requests()
                .into_iter()
                .filter_map(|request| request.authorization)
                .collect();
            sent.dedup();
            sent
        };
        assert_eq!(sent(&fixture.server), ["Basic dG9rOg=="], "{format:?}");
        assert_eq!(sent(&second), ["Basic dG9rMjo="], "{format:?}");
        assert!(sent(&plain).is_empty(), "{format:?}");
    }
}

#[test]
fn callback_is_called_with_the_request_context_then_store() {
    for format in Format::ALL {
        let fixture = token_server(format);
        let calls = Calls::default();
        let outcome = push_with(&fixture, |p| {
            p.with_credentials(recording(&calls, || Ok(Some(basic(TOKEN))), || Ok(())))
        })
        .expect("push succeeds");
        assert!(
            matches!(outcome.destinations[0].updates[0].status, push::Status::Ok),
            "{format:?}"
        );
        let calls = calls.borrow();
        assert_eq!(calls.len(), 2, "{format:?}: {calls:?}");
        assert!(
            calls[0].starts_with(&format!(
                "get url={} authtype=true www-authenticate=[\"Basic realm=\\\"test\\\"\"]",
                fixture.server.url("srv.git")
            )),
            "{format:?}: {calls:?}"
        );
        assert_eq!(calls[1], "store", "{format:?}");
    }
}

#[test]
fn callback_can_send_a_bearer_token() {
    for format in Format::ALL {
        let fixture = Fixture::new(format, true, Some(Auth::Bearer("sekrit".into())));
        let calls = Calls::default();
        let encoded = || {
            Ok(Some(gix::sec::identity::Credentials::Encoded {
                authtype: "Bearer".into(),
                credential: "sekrit".into(),
                oauth_refresh_token: None,
            }))
        };
        push_with(&fixture, |p| {
            p.with_credentials(recording(&calls, encoded, || Ok(())))
        })
        .expect("push succeeds");
        assert_eq!(
            calls.borrow().last().map(String::as_str),
            Some("store"),
            "{format:?}"
        );
        assert_eq!(
            fixture.state().requests,
            [
                get("refs", None),
                get("refs", Some("Bearer")),
                post(Some("Bearer"))
            ],
            "{format:?}"
        );
    }
}

#[test]
fn callback_errors() {
    for format in Format::ALL {
        // An error obtaining credentials is an authentication failure.
        let fixture = token_server(format);
        let calls = Calls::default();
        let err = push_with(&fixture, |p| {
            p.with_credentials(recording(&calls, || Err(failure()), || Ok(())))
        })
        .expect_err("no credentials");
        assert!(
            matches!(*err.error, push::Error::Authentication(_)),
            "{format:?}: {err:?}"
        );
        assert_eq!(fixture.state().requests, [get("refs", None)], "{format:?}");

        // Failing to store accepted credentials does not fail the push.
        let fixture = token_server(format);
        let calls = Calls::default();
        let outcome = push_with(&fixture, |p| {
            p.with_credentials(recording(
                &calls,
                || Ok(Some(basic(TOKEN))),
                || Err(failure()),
            ))
        })
        .expect("push succeeds");
        assert!(
            matches!(outcome.destinations[0].updates[0].status, push::Status::Ok),
            "{format:?}"
        );
        assert_eq!(
            calls.borrow().last().map(String::as_str),
            Some("store"),
            "{format:?}"
        );

        // Failing to erase refused credentials leaves the authentication failure.
        let fixture = token_server(format);
        let calls = Calls::default();
        let err = push_with(&fixture, |p| {
            p.with_credentials(recording(
                &calls,
                || Ok(Some(basic("wrong"))),
                || Err(failure()),
            ))
        })
        .expect_err("credentials refused");
        assert!(
            matches!(*err.error, push::Error::Authentication(_)),
            "{format:?}: {err:?}"
        );
        assert_eq!(
            calls.borrow().last().map(String::as_str),
            Some("erase"),
            "{format:?}"
        );
    }
}

#[test]
fn callback_is_not_called_for_plain_http() {
    for format in Format::ALL {
        let fixture = Fixture::new(format, false, Some(Auth::Token(TOKEN.into())));
        let calls = Calls::default();
        let err = push_with(&fixture, |p| {
            p.with_credentials(recording(&calls, || Ok(Some(basic(TOKEN))), || Ok(())))
        })
        .expect_err("credentials are not sent");
        assert!(
            matches!(*err.error, push::Error::Authentication(_)),
            "{format:?}: {err:?}"
        );
        assert!(calls.borrow().is_empty(), "{format:?}");
        assert_eq!(fixture.state().requests, [get("refs", None)], "{format:?}");
    }
}

#[test]
fn without_credentials_nothing_is_sent() {
    for format in Format::ALL {
        let fixture = token_server(format);
        // A helper is configured but not asked for, since credentials were not requested.
        fixture.helper(&token_helper());
        let err = push_with(&fixture, |p| p).expect_err("no credentials");
        assert!(
            matches!(*err.error, push::Error::Authentication(_)),
            "{format:?}: {err:?}"
        );
        let state = fixture.state();
        assert!(state.helper_log.is_empty(), "{format:?}");
        assert_eq!(state.requests, [get("refs", None)], "{format:?}");
    }
}

#[test]
fn the_last_credentials_setting_applies() {
    for format in Format::ALL {
        let fixture = token_server(format);
        fixture.helper(&token_helper());
        let calls = Calls::default();
        push_with(&fixture, |p| {
            p.with_credentials(recording(&calls, || Ok(None), || Ok(())))
                .with_credential_helpers()
        })
        .expect("the helper's credentials are used");
        assert!(calls.borrow().is_empty(), "{format:?}");
        assert_eq!(
            fixture.state().helper_log,
            log(&["get", "store"]),
            "{format:?}"
        );

        let fixture = token_server(format);
        fixture.helper(&["username=wrong", "password="]);
        let calls = Calls::default();
        push_with(&fixture, |p| {
            p.with_credential_helpers().with_credentials(recording(
                &calls,
                || Ok(Some(basic(TOKEN))),
                || Ok(()),
            ))
        })
        .expect("the callback's credentials are used");
        assert_eq!(
            calls.borrow().last().map(String::as_str),
            Some("store"),
            "{format:?}"
        );
        assert!(fixture.state().helper_log.is_empty(), "{format:?}");
    }
}

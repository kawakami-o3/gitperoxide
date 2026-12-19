//! Settings scoped to URLs (`http.<url>.*`, `credential.<url>.*`), compared between the git CLI
//! and gitperoxide: which extra headers are sent, which redirects are followed, and what the
//! credential helpers are asked.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use gitperoxide::{fetch, gix, push};
use gitperoxide_testsuite::driver::{
    Driver, Expect, GitCli, Gitperoxide, PushRequest, PushResult, Remote, UpdateSpec,
    run_gitperoxide,
};
use gitperoxide_testsuite::git::{self, Format};
use gitperoxide_testsuite::server::{Auth, Redirect, Server};
use gitperoxide_testsuite::tls::{self, TestCa};

const MAIN: &str = "refs/heads/main";
const TOKEN: &str = "tok";

/// A client repository with a remote `origin` at `srv.git` on a server, over TLS if `tls`.
///
/// The server's `main` is at `c1`; the client's `main` is at `c2`, a child of `c1`.
struct Fixture {
    dir: tempfile::TempDir,
    server: Server,
    ca: TestCa,
    tls: bool,
    client: PathBuf,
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
            c2,
        }
    }

    /// The URL of the server with `path`, like `http://127.0.0.1:1234/srv.git`.
    fn url(&self, path: &str) -> String {
        self.server.url(path)
    }

    /// Append `text` to the client's configuration as it is, to keep the order of sections.
    fn append_config(&self, text: &str) {
        let config = self.client.join(".git/config");
        let mut content = std::fs::read_to_string(&config).expect("read config");
        content.push_str(text);
        std::fs::write(&config, content).expect("write config");
    }

    fn helper_log(&self, name: &str) -> PathBuf {
        self.dir.path().join(format!("{name}.log"))
    }

    /// A credential helper `name` that logs its input for `get` and answers with the token.
    fn helper(&self, name: &str) -> String {
        let script = self.dir.path().join(format!("{name}.sh"));
        let text = format!(
            "#!/bin/sh\nif [ \"$1\" = get ]; then\n  cat >> '{log}'\n  echo --- >> '{log}'\n  \
             echo username={TOKEN}\n  echo password=\nelse\n  cat > /dev/null\nfi\n",
            log = git::shell_path(&self.helper_log(name)),
        );
        std::fs::write(&script, text).expect("write helper");
        make_executable(&script);
        git::credential_helper(&script)
    }

    /// The `get` requests helper `name` received, each as its sorted `protocol`, `host`, `path`
    /// and `username` lines.
    /// The server's address is written as `<server>`, since it differs between fixtures.
    fn helper_input(&self, name: &str) -> Vec<Vec<String>> {
        let base = self.url("");
        let address = base
            .trim_end_matches('/')
            .split_once("://")
            .map_or(base.as_str(), |(_, address)| address);
        let log = std::fs::read_to_string(self.helper_log(name))
            .unwrap_or_default()
            .replace(address, "<server>");
        log.split("---\n")
            .filter(|request| !request.trim().is_empty())
            .map(|request| {
                // The order of the lines means nothing to a helper, and gix writes `path` first.
                let mut lines: Vec<String> = request
                    .lines()
                    .filter(|line| {
                        ["protocol=", "host=", "path=", "username="]
                            .iter()
                            .any(|key| line.starts_with(key))
                    })
                    .map(str::to_owned)
                    .collect();
                lines.sort();
                lines
            })
            .collect()
    }

    /// A push of `c2` to `main` of `origin`, trusting the test CA over TLS.
    fn request(&self) -> PushRequest {
        let mut request = PushRequest::new(
            Remote::Named("origin".into()),
            vec![UpdateSpec::new(&self.c2, MAIN, Expect::FastForward)],
        );
        if self.tls {
            request.ca_file = Some(self.ca.ca_file().to_owned());
        }
        request
    }

    /// The `X-*` headers of each request the server received, in order.
    fn extra_headers(&self) -> Vec<Vec<String>> {
        self.server
            .requests()
            .into_iter()
            .map(|request| {
                request
                    .headers
                    .into_iter()
                    .filter(|(name, _)| name.to_ascii_lowercase().starts_with("x-"))
                    .map(|(name, value)| format!("{}: {value}", name.to_ascii_lowercase()))
                    .collect()
            })
            .collect()
    }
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

/// The result of a push without its message.
fn kind(result: PushResult) -> PushResult {
    match result {
        PushResult::Error(_) => PushResult::Error(String::new()),
        PushResult::AuthenticationError(_) => PushResult::AuthenticationError(String::new()),
        other => other,
    }
}

/// Push with `driver` from a fresh fixture that `setup` configured, and return the result and
/// what `observe` reads from the fixture after the push.
fn push_with<T>(
    driver: &dyn Driver,
    format: Format,
    fixture: &dyn Fn(Format) -> Fixture,
    setup: &dyn Fn(&Fixture),
    observe: &dyn Fn(&Fixture) -> T,
) -> (PushResult, T) {
    let fixture = fixture(format);
    setup(&fixture);
    let report = driver.push_all(&fixture.client, &fixture.request());
    let result = report.single().pop().expect("one result");
    (kind(result), observe(&fixture))
}

/// Push with git and with gitperoxide, check that both agree, and return what they agree on.
fn compare<T: PartialEq + std::fmt::Debug>(
    format: Format,
    fixture: &dyn Fn(Format) -> Fixture,
    setup: &dyn Fn(&Fixture),
    observe: &dyn Fn(&Fixture) -> T,
) -> (PushResult, T) {
    let git = push_with(&GitCli, format, fixture, setup, observe);
    let ours = push_with(&Gitperoxide, format, fixture, setup, observe);
    assert_eq!(git, ours, "{format:?}: git and gitperoxide disagree");
    ours
}

fn plain(format: Format) -> Fixture {
    Fixture::new(format, false, None)
}

fn token_server(format: Format) -> Fixture {
    Fixture::new(format, true, Some(Auth::Token(TOKEN.into())))
}

/// `http.extraHeader` is read from the sections that match the URL, with git's rules: a value
/// after a section that matches more closely is passed over, and the others add up.
#[test]
fn extra_headers_are_chosen_as_git_chooses_them() {
    for format in Format::ALL {
        // (configuration, with `{url}` for the server's URL without a path)
        let cases = [
            // Only the matching section of the right path counts.
            "[http \"{url}/srv.git\"]\n\textraHeader = X-A: 1\n\
             [http \"{url}/other.git\"]\n\textraHeader = X-B: 2\n",
            // A shorter path first, then a longer one: both.
            "[http \"{url}/\"]\n\textraHeader = X-A: 1\n\
             [http \"{url}/srv.git\"]\n\textraHeader = X-B: 2\n",
            // A longer path first: the shorter one is passed over.
            "[http \"{url}/srv.git\"]\n\textraHeader = X-B: 2\n\
             [http \"{url}/\"]\n\textraHeader = X-A: 1\n",
            // `[http]` first, then the URL: both. The other way round: the URL's only.
            "[http]\n\textraHeader = X-A: 1\n[http \"{url}\"]\n\textraHeader = X-B: 2\n",
            "[http \"{url}\"]\n\textraHeader = X-B: 2\n[http]\n\textraHeader = X-A: 1\n",
            // An empty value removes those before it.
            "[http]\n\textraHeader = X-A: 1\n[http \"{url}\"]\n\textraHeader =\n\
             \textraHeader = X-B: 2\n",
            // A path prefix only counts at a `/`.
            "[http \"{url}/srv\"]\n\textraHeader = X-A: 1\n",
            // A wildcard host label matches one label; `127.0.0.1` has no labels to match `*.*`.
            "[http \"http://*.0.0.1\"]\n\textraHeader = X-A: 1\n",
        ];
        for config in cases {
            let setup = |f: &Fixture| {
                let base = f.url("");
                let base = base.trim_end_matches('/');
                f.append_config(&config.replace("{url}", base));
            };
            let (result, _) = compare(format, &plain, &setup, &Fixture::extra_headers);
            assert_eq!(result, PushResult::Ok, "{format:?} {config}");
        }
    }
}

/// `http.<url>.followRedirects=false` stops the redirect for that URL only, as in git.
#[test]
fn redirects_are_configured_by_url() {
    for format in Format::ALL {
        for (config, pushed) in [
            ("[http \"{old}\"]\n\tfollowRedirects = false\n", false),
            ("[http \"{other}\"]\n\tfollowRedirects = false\n", true),
            (
                "[http]\n\tfollowRedirects = false\n[http \"{old}\"]\n\tfollowRedirects = true\n",
                true,
            ),
        ] {
            let setup = |f: &Fixture| {
                f.server.redirect(
                    "old.git",
                    Redirect {
                        status: 302,
                        to: f.url("srv.git"),
                        exact: false,
                        methods: Vec::new(),
                    },
                );
                git::run(
                    &f.client,
                    &["remote", "set-url", "origin", &f.url("old.git")],
                );
                f.append_config(
                    &config
                        .replace("{old}", &f.url("old.git"))
                        .replace("{other}", &f.url("other.git")),
                );
            };
            let (result, _) = compare(format, &plain, &setup, &|_| ());
            assert_eq!(
                result == PushResult::Ok,
                pushed,
                "{format:?} {config}: {result:?}"
            );
        }
    }
}

/// The credential helpers and `credential.username` are chosen by the URL with git's rules, and
/// the helpers get the same input as from git.
#[test]
fn credential_settings_are_chosen_as_git_chooses_them() {
    for format in Format::ALL {
        // (configuration with `{url}` for the server's URL without a path, `{a}` and `{b}` for
        // two helpers)
        let cases = [
            // A path prefix at a `/` matches; `useHttpPath` sends the path.
            "[credential \"{url}/srv.git\"]\n\thelper = {a}\n\tusername = alice\n",
            "[credential \"{url}/srv\"]\n\thelper = {b}\n[credential]\n\thelper = {a}\n",
            "[credential]\n\thelper = {a}\n\tuseHttpPath = true\n\tusername = carol\n",
            // Every matching section counts, in order; an empty helper removes those before.
            "[credential \"{url}\"]\n\thelper = {b}\n[credential]\n\thelper =\n\thelper = {a}\n",
            "[credential]\n\tusername = bob\n[credential \"{url}\"]\n\tusername = alice\n\
             \thelper = {a}\n",
            // A pattern that is not a whole URL is compared with the user name read so far.
            "[credential]\n\tusername = alice\n\thelper = {b}\n\
             [credential \"alice@{host}\"]\n\thelper = {a}\n",
            "[credential \"alice@{host}\"]\n\thelper = {b}\n\
             [credential]\n\tusername = alice\n\thelper = {a}\n",
            // An empty user name reaches the helper as it is.
            "[credential]\n\tusername =\n\thelper = {a}\n",
        ];
        for config in cases {
            let setup = |f: &Fixture| {
                let base = f.url("");
                let base = base.trim_end_matches('/');
                let host = base.split_once("://").map_or(base, |(_, host)| host);
                let config = config
                    .replace("{url}", base)
                    .replace("{host}", host)
                    .replace("{a}", &f.helper("a"))
                    .replace("{b}", &f.helper("b"));
                f.append_config(&config);
            };
            let observe = |f: &Fixture| (f.helper_input("a"), f.helper_input("b"));
            let (_, (a, b)) = compare(format, &token_server, &setup, &observe);
            assert!(
                !a.is_empty() || !b.is_empty(),
                "{format:?} {config}: a helper ran"
            );
        }
    }
}

/// A `credential.*` key without a value fails as in git, but only once credentials are asked for.
#[test]
fn credential_settings_git_fails_on_are_errors_of_the_configuration() {
    for format in Format::ALL {
        for (auth, fails) in [(Some(Auth::Token(TOKEN.into())), true), (None, false)] {
            let fixture = |format| Fixture::new(format, true, auth.clone());
            let setup = |f: &Fixture| {
                f.append_config(&format!(
                    "[credential]\n\thelper = {}\n\tinteractive\n",
                    f.helper("a")
                ));
            };
            let (result, _) = compare(format, &fixture, &setup, &|_| ());
            assert_eq!(result != PushResult::Ok, fails, "{format:?}: {result:?}");
            if fails {
                let f = fixture(format);
                setup(&f);
                let error = push_error(&f, |p| p.with_credential_helpers());
                assert!(
                    error
                        .as_deref()
                        .is_some_and(|error| error.starts_with("Configure(")),
                    "{format:?}: {error:?}"
                );
            }
        }
    }
}

/// Push `c2` to `main` of `origin` with gitperoxide alone, and return why it failed, as `Debug`
/// text, if it did.
fn push_error(
    f: &Fixture,
    configure: impl FnOnce(push::Prepare<'_>) -> push::Prepare<'_>,
) -> Option<String> {
    let update = push::Update {
        local: Some(gix::ObjectId::from_hex(f.c2.as_bytes()).expect("valid id")),
        remote_ref: MAIN.try_into().expect("valid ref name"),
        expect: push::Expect::FastForward,
    };
    let ca = f.ca.ca_file().to_owned();
    let result = run_gitperoxide(
        &f.client,
        &Remote::Named("origin".into()),
        vec![update],
        |p| {
            configure(p).with_http_client(Box::new(move |builder| {
                let pem = std::fs::read(&ca).expect("read CA");
                let cert = gitperoxide::reqwest::Certificate::from_pem(&pem).expect("valid CA");
                Ok(builder.add_root_certificate(cert))
            }))
        },
        &mut gix::progress::Discard,
    );
    result.err().map(|failure| format!("{:?}", failure.error))
}

/// The callback gets the configured user name in the request, in its field and in its URL.
#[test]
fn callbacks_get_the_configured_user_name() {
    for format in Format::ALL {
        for (username, in_url) in [("alice", true), ("", false)] {
            let f = token_server(format);
            f.append_config(&format!(
                "[credential \"{}\"]\n\tusername = {username}\n",
                f.url("")
            ));
            // The user name field and the URL of each request.
            type Seen = Vec<(Option<String>, Option<String>)>;
            let seen: Arc<Mutex<Seen>> = Arc::default();
            let record = seen.clone();
            push_error(&f, move |p| {
                p.with_credentials(Box::new(move |action| {
                    if let gix::credentials::helper::Action::Get(context) = &action {
                        record.lock().expect("record").push((
                            context.username.clone(),
                            context.url.as_ref().map(ToString::to_string),
                        ));
                    }
                    Ok(None)
                }))
            });
            let seen = seen.lock().expect("record");
            let (field, url) = seen.first().expect("the callback is called");
            assert_eq!(field.as_deref(), Some(username), "{format:?}");
            assert_eq!(
                url.as_deref()
                    .is_some_and(|url| url.contains(&format!("://{username}@"))),
                in_url,
                "{format:?}: {url:?}"
            );
        }
    }
}

/// A fetch reads the same settings: the headers of a matching section are sent.
#[test]
fn fetches_send_the_headers_of_matching_sections() {
    for format in Format::ALL {
        let f = plain(format);
        f.append_config(&format!(
            "[http \"{}\"]\n\textraHeader = X-A: 1\n[http \"{}\"]\n\textraHeader = X-B: 2\n",
            f.url("srv.git"),
            f.url("other.git")
        ));
        tls::install_crypto_provider();
        let repo = gitperoxide_testsuite::driver::open(&f.client);
        fetch::prepare(&repo, "origin".into())
            .execute(
                &mut gix::progress::Discard,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .expect("fetch");
        let headers = f.extra_headers();
        assert!(!headers.is_empty(), "{format:?}");
        assert!(
            headers
                .iter()
                .all(|headers| headers == &["x-a: 1".to_owned()]),
            "{format:?}: {headers:?}"
        );
    }
}

/// gix reads the files of one `[include]` section with several paths in reverse order, so headers
/// from them are sent in another order than git sends them. Known issue "Several paths in one
/// include section".
#[test]
fn several_paths_of_one_include_section_are_read_in_reverse() {
    for format in Format::ALL {
        let setup = |f: &Fixture| {
            for (name, header) in [("a", "X-A: 1"), ("b", "X-B: 2")] {
                let file = f.dir.path().join(format!("{name}.config"));
                std::fs::write(&file, format!("[http]\n\textraHeader = {header}\n"))
                    .expect("write included file");
            }
            let path = |name: &str| git::shell_path(&f.dir.path().join(format!("{name}.config")));
            f.append_config(&format!(
                "[include]\n\tpath = {}\n\tpath = {}\n",
                path("a"),
                path("b")
            ));
        };
        let first = |f: &Fixture| f.extra_headers().into_iter().next().unwrap_or_default();
        let git = push_with(&GitCli, format, &plain, &setup, &first);
        assert_eq!(
            git,
            (
                PushResult::Ok,
                vec!["x-a: 1".to_owned(), "x-b: 2".to_owned()]
            )
        );

        // The drivers open repositories without includes, so open this one with them.
        let f = plain(format);
        setup(&f);
        let mut permissions = gix::open::Permissions::isolated();
        permissions.config.includes = true;
        tls::install_crypto_provider();
        let repo = gix::open_opts(
            &f.client,
            gix::open::Options::isolated().permissions(permissions),
        )
        .expect("open client");
        let c2 = gix::ObjectId::from_hex(f.c2.as_bytes()).expect("valid id");
        push::prepare(&repo, "origin".into())
            .update(push::Update {
                local: Some(c2),
                remote_ref: MAIN.try_into().expect("valid ref name"),
                expect: push::Expect::FastForward,
            })
            .execute(
                &mut gix::progress::Discard,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .expect("push");
        assert_eq!(
            first(&f),
            ["x-b: 2".to_owned(), "x-a: 1".to_owned()],
            "{format:?}"
        );
    }
}

/// The path a helper gets has no slash at its ends, also where the remote's URL has one.
#[test]
fn helpers_get_the_path_without_slashes_at_its_ends() {
    for format in Format::ALL {
        let setup = |f: &Fixture| {
            git::run(
                &f.client,
                &["remote", "set-url", "origin", &f.url("srv.git/")],
            );
            f.append_config(&format!(
                "[credential]\n\thelper = {}\n\tuseHttpPath = true\n",
                f.helper("a")
            ));
        };
        let (result, input) = compare(format, &token_server, &setup, &|f| f.helper_input("a"));
        assert_eq!(result, PushResult::Ok, "{format:?}");
        assert_eq!(
            input,
            [["host=<server>", "path=srv.git", "protocol=https"]],
            "{format:?}"
        );
    }
}

/// A clone sends the headers of the sections that match the URL, as `git clone` does.
#[test]
fn clones_send_the_headers_of_matching_sections() {
    use gitperoxide_testsuite::clone as cloning;
    for format in Format::ALL {
        let headers = |ours: bool| {
            let f = plain(format);
            let srv = f.url("srv.git");
            let other = f.url("other.git");
            let settings = [
                ("http.extraHeader", "X-A: 1"),
                (&*format!("http.{srv}.extraHeader"), "X-B: 2"),
                (&*format!("http.{other}.extraHeader"), "X-C: 3"),
            ];
            let settings: Vec<(&str, &str)> = settings.to_vec();
            if ours {
                cloning::clone(&srv, &f.dir.path().join("ours"), &settings, |p| p).expect("clone");
            } else {
                let output = cloning::git_clone(f.dir.path(), &settings, &srv, "git");
                assert!(output.status.success(), "{output:?}");
            }
            f.extra_headers()
        };
        let git = headers(false);
        assert!(!git.is_empty(), "{format:?}");
        assert!(
            git.iter()
                .all(|h| h == &["x-a: 1".to_owned(), "x-b: 2".to_owned()]),
            "{format:?}: {git:?}"
        );
        assert_eq!(headers(true), git, "{format:?}");
    }
}

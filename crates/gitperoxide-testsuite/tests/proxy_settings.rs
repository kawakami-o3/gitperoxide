//! git's settings of proxies, and the variables that count where there are none.
//!
//! Every operation runs in a process of its own, with its own variables, and nothing but the
//! settings tells it about a proxy. What the proxies were asked for is compared.

use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

use gitperoxide::reqwest;
use gitperoxide::{clone, fetch, gix, pull, push};
use gitperoxide_testsuite::fetch::Repo;
use gitperoxide_testsuite::git::{self, Format};
use gitperoxide_testsuite::proxy::{Asked, Proxy};
use gitperoxide_testsuite::server::{Redirect, Server};
use gitperoxide_testsuite::tls::{self, TestCa};

const TRACKING: &str = "refs/remotes/origin/main";

/// What [`in_a_process`] does, with arguments for some after a space.
const OPERATION: &str = "GITPEROXIDE_TEST_OPERATION";
/// How it does it: words of `helpers`, `callback`, `skip-tls`, `trust` and `proxy=<url>`, where
/// `proxy=` is for none.
const OPTIONS: &str = "GITPEROXIDE_TEST_OPTIONS";
/// Overrides at the opening of the repository, one on a line.
const OVERRIDES: &str = "GITPEROXIDE_TEST_OVERRIDES";
/// What a process prints if the callback for credentials was called.
const CALLED: &str = "the callback was called";

struct Fixture {
    dir: tempfile::TempDir,
    http: Server,
    https: Server,
    client: Repo,
    ca: TestCa,
    /// The proxies `{a}`, `{b}` and `{c}`.
    proxies: [Proxy; 3],
    /// `{login}`, which asks for the login `u:p`.
    login: Proxy,
    /// `{tls}`, to which connections are over TLS.
    tls: Proxy,
}

/// How an operation ended.
#[derive(Debug, PartialEq, Eq)]
struct Ended {
    success: bool,
    /// Each different request to a proxy, in order, after the name of the proxy.
    asked: Vec<String>,
    /// The last login that a proxy got.
    login: Option<String>,
}

/// Which implementation runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum By {
    Git,
    Own,
}

impl Fixture {
    fn new() -> Fixture {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let root = dir.path().join("root");
        let srv = Repo::init(&root.join("srv.git"), Format::Sha1, true);
        srv.commit("refs/heads/main", "c1");
        let client = Repo::init(&dir.path().join("client"), Format::Sha1, false);
        let ca = TestCa::new(dir.path());
        Fixture {
            http: Server::start(&root),
            https: Server::start_tls(&root, &ca),
            client,
            proxies: [Proxy::start(), Proxy::start(), Proxy::start()],
            login: Proxy::start_with_login("u:p"),
            tls: Proxy::start_tls(&ca),
            ca,
            dir,
        }
    }

    fn named(&self) -> [(&str, &Proxy); 5] {
        let [a, b, c] = &self.proxies;
        [
            ("a", a),
            ("b", b),
            ("c", c),
            ("login", &self.login),
            ("tls", &self.tls),
        ]
    }

    /// `text` with the addresses of proxies and of the servers in it.
    fn fill(&self, text: &str) -> String {
        let mut text = text
            .replace("{http}", &self.http.port().to_string())
            .replace("{https}", &self.https.port().to_string())
            .replace("{ca}", &git::shell_path(self.ca.ca_file()));
        for (name, proxy) in self.named() {
            text = text.replace(&format!("{{{name}}}"), &proxy.address());
        }
        text
    }

    /// Run `operation` with a repository that has `url` as `origin` and the settings `config`.
    fn run(
        &self,
        by: By,
        operation: &str,
        url: &str,
        config: &str,
        env: &[(&str, &str)],
    ) -> (Ended, String) {
        let path = self.client.git_dir.join("config");
        let before = std::fs::read(&path).expect("read the configuration");
        // Git for Windows uses schannel by default, which checks the revocation status of the test
        // CA and fails.
        if cfg!(windows) {
            self.client.configure("[http]\nsslBackend = openssl\n");
        }
        self.client.configure(&format!(
            "[remote \"origin\"]\nurl = {}\nfetch = +refs/heads/*:refs/remotes/origin/*\n\
             [branch \"main\"]\nremote = origin\nmerge = refs/heads/main\n{}\n",
            self.fill(url),
            self.fill(config)
        ));
        let operation = self.fill(operation);
        let mut cmd = match by {
            By::Git => {
                let mut cmd = Command::new("git");
                cmd.args(operation.split(' '));
                cmd
            }
            By::Own => {
                let mut cmd = Command::new(std::env::current_exe().expect("this program"));
                cmd.args(["--exact", "in_a_process", "--nocapture"])
                    .env(OPERATION, &operation)
                    .env("GITPEROXIDE_TEST_CA", self.ca.ca_file());
                cmd
            }
        };
        git::isolate(&mut cmd);
        for (_, proxy) in self.named() {
            proxy.take();
        }
        let out = cmd
            .current_dir(&self.client.path)
            // gitperoxide refuses the form of the date.
            .env_remove("GIT_COMMITTER_DATE")
            .envs(env.iter().map(|(name, value)| (name, self.fill(value))))
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run the process");
        std::fs::write(&path, before).expect("restore the configuration");
        std::fs::remove_file(self.client.git_dir.join(TRACKING)).ok();
        let mut asked = Vec::new();
        let mut login = None;
        for (name, proxy) in self.named() {
            for Asked { what, login: sent } in proxy.take() {
                let what = format!("{name} {what}")
                    .replace(&format!(":{}", self.http.port()), ":http")
                    .replace(&format!(":{}", self.https.port()), ":https");
                if !asked.contains(&what) {
                    asked.push(what);
                }
                login = sent.or(login);
            }
        }
        let output = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let success = out.status.success();
        (
            Ended {
                success,
                asked,
                login,
            },
            output,
        )
    }

    /// Fetch with git and with gitperoxide, which must ask the same proxies for the same.
    fn same(&self, url: &str, config: &str, env: &[(&str, &str)]) -> Ended {
        let (git, git_output) = self.run(By::Git, "fetch --quiet origin", url, config, env);
        let (own, own_output) = self.run(By::Own, "fetch", url, config, env);
        assert_eq!(
            own, git,
            "{url} {config} {env:?}\n{own_output}\n{git_output}"
        );
        own
    }
}

/// Not a test of its own: what [`Fixture::run()`] runs, which fails if the operation does.
#[test]
fn in_a_process() {
    static WAS_CALLED: AtomicBool = AtomicBool::new(false);
    let Ok(operation) = std::env::var(OPERATION) else {
        return;
    };
    tls::install_crypto_provider();
    let options = std::env::var(OPTIONS).unwrap_or_default();
    let has = |option: &str| options.split(' ').any(|word| word == option);
    let overrides = std::env::var(OVERRIDES).unwrap_or_default();
    let open = gix::open::Options::default()
        .config_overrides(overrides.lines().map(gix::bstr::BString::from));
    let interrupt = AtomicBool::new(false);
    let mut progress = gix::progress::Discard;
    macro_rules! configure {
        ($prepare:expr) => {{
            let mut prepare = $prepare.skip_tls_settings(has("skip-tls"));
            if let Some(url) = options
                .split(' ')
                .find_map(|word| word.strip_prefix("proxy="))
            {
                prepare = prepare.proxy(match url {
                    "" => fetch::Proxy::Direct,
                    url => fetch::Proxy::Url(url.into()),
                });
            }
            if has("helpers") {
                prepare = prepare.with_credential_helpers();
            }
            if has("callback") {
                prepare = prepare.with_credentials(Box::new(|_| {
                    WAS_CALLED.store(true, Ordering::SeqCst);
                    Ok(None)
                }));
            }
            if has("trust") {
                prepare = prepare.with_http_client(Box::new(|builder| {
                    let ca = std::env::var_os("GITPEROXIDE_TEST_CA").expect("a CA");
                    let pem = std::fs::read(ca).expect("read CA certificate");
                    let ca = reqwest::Certificate::from_pem(&pem).expect("valid CA certificate");
                    Ok(builder.tls_certs_only([ca]))
                }));
            }
            prepare
        }};
    }
    let result: Result<(), Box<dyn std::error::Error>> = match operation.split_once(' ') {
        Some(("clone", url)) => configure!(clone::prepare(url.into(), "cloned"))
            .with_open_options(open)
            .execute(&mut progress, &interrupt)
            .map(drop)
            .map_err(Into::into),
        found => {
            let repo = gix::open_opts(".", open).expect("open repository");
            match found {
                Some(("push", to)) => {
                    let to = to.into();
                    let prepare = match operation.contains("://") {
                        true => push::prepare_url(&repo, to),
                        false => push::prepare(&repo, to),
                    };
                    let update = push::Update {
                        local: None,
                        remote_ref: "refs/heads/gone".try_into().expect("valid name"),
                        expect: push::Expect::Force,
                    };
                    configure!(prepare.update(update))
                        .execute(&mut progress, &interrupt)
                        .map(drop)
                        .map_err(Into::into)
                }
                None if operation == "pull" => {
                    configure!(pull::fast_forward(&repo, pull::Mode::Safe))
                        .execute(&mut progress, &interrupt)
                        .map(drop)
                        .map_err(Into::into)
                }
                Some(("fetch", url)) => configure!(fetch::prepare_url(&repo, url.into()))
                    .execute(&mut progress, &interrupt)
                    .map(drop)
                    .map_err(Into::into),
                _ => configure!(fetch::prepare(&repo, "origin".into()))
                    .execute(&mut progress, &interrupt)
                    .map(drop)
                    .map_err(Into::into),
            }
        }
    };
    if WAS_CALLED.load(Ordering::SeqCst) {
        println!("{CALLED}");
    }
    if let Err(err) = result {
        let mut message = format!("{err:?}\n{err}");
        let mut source = err.source();
        while let Some(err) = source {
            message.push_str(&format!(": {err}"));
            source = err.source();
        }
        panic!("{message}");
    }
}

/// A host that only a proxy finds.
const HTTP: &str = "http://r.invalid:{http}/srv.git";
/// The host that is in the certificate of the server.
const HTTPS: &str = "https://localhost:{https}/srv.git";
const TRUST: &str = "[http]\nsslCAInfo = {ca}\n";

#[test]
fn proxies_are_chosen_as_git_chooses_them() {
    let f = Fixture::new();
    let asks = |ended: Ended, expected: &str| {
        let first = ended.asked.first().map_or("-", |what| &what[..1]);
        assert_eq!((first, ended.success), (expected, true), "{ended:?}");
    };
    let named = "[remote \"origin\"]\nproxy = {a}\n";
    let general = "[http]\nproxy = {b}\n";
    for (config, expected) in [
        (format!("{named}{general}"), "a"),
        (general.to_owned(), "b"),
        (
            format!("{general}[http \"http://r.invalid:{{http}}\"]\nproxy = {{c}}\n"),
            "c",
        ),
        (
            format!("[http \"http://other.invalid\"]\nproxy = {{c}}\n{general}"),
            "b",
        ),
    ] {
        let variables = [("http_proxy", "127.0.0.1:1"), ("all_proxy", "127.0.0.1:1")];
        asks(f.same(HTTP, &config, &variables), expected);
    }
    // An empty value is for none, whatever comes after.
    let direct = "http://127.0.0.1:{http}/srv.git";
    asks(
        f.same(direct, "[http]\nproxy =\n", &[("http_proxy", "{a}")]),
        "-",
    );
    let none = format!("{general}[remote \"origin\"]\nproxy =\n");
    asks(f.same(direct, &none, &[]), "-");
    for (url, variables, expected) in [
        (direct, &[][..], "-"),
        (direct, &[("http_proxy", "{a}"), ("all_proxy", "{b}")], "a"),
        (direct, &[("all_proxy", "{b}"), ("https_proxy", "{a}")], "b"),
        (direct, &[("ALL_PROXY", "{b}")], "b"),
        (direct, &[("http_proxy", ""), ("all_proxy", "{b}")], "-"),
        (
            direct,
            &[("http_proxy", "{a}"), ("no_proxy", "127.0.0.1")],
            "-",
        ),
        (
            direct,
            &[("http_proxy", "{a}"), ("NO_PROXY", "x,127.0.0.0/8")],
            "-",
        ),
        (
            direct,
            &[("http_proxy", "{a}"), ("NO_PROXY", "*"), ("no_proxy", "x")],
            "a",
        ),
        (HTTPS, &[("https_proxy", "{a}"), ("http_proxy", "{b}")], "a"),
        (HTTPS, &[("HTTPS_PROXY", "{a}")], "a"),
        (HTTPS, &[("http_proxy", "{b}")], "-"),
        (
            HTTPS,
            &[("https_proxy", "{a}"), ("no_proxy", ".LOCALHOST")],
            "-",
        ),
        (
            HTTPS,
            &[("https_proxy", "{a}"), ("no_proxy", "localhost:{https}")],
            "a",
        ),
    ] {
        // Names of variables are the same in any case on Windows.
        let doubled = variables.iter().any(|(name, _)| *name == "NO_PROXY")
            && variables.iter().any(|(name, _)| *name == "no_proxy");
        if !(cfg!(windows) && doubled) {
            asks(f.same(url, TRUST, variables), expected);
        }
    }
    // CGI programs get what a client sends as `Proxy` in this variable.
    if !cfg!(windows) {
        asks(f.same(direct, "", &[("HTTP_PROXY", "{a}")]), "-");
    }
}

#[test]
fn every_kind_of_proxy_is_used_as_git_uses_it() {
    let f = Fixture::new();
    for (proxy, by_name) in [
        ("{a}", true),
        ("http://{a}", true),
        ("http://{a}/", true),
        ("socks5h://{a}", true),
        ("socks4a://{a}", true),
        // These get the address, for which the host must be found.
        ("socks5://{a}", false),
        ("socks4://{a}", false),
        ("socks://{a}", false),
    ] {
        let config = format!("{TRUST}proxy = {proxy}\n");
        let http = match by_name {
            true => HTTP,
            false => "http://127.0.0.1:{http}/srv.git",
        };
        let https = match by_name {
            true => HTTPS,
            false => "https://127.0.0.1:{https}/srv.git",
        };
        for url in [http, https] {
            let ended = f.same(url, &config, &[]);
            assert!(ended.success && !ended.asked.is_empty(), "{url} {proxy}");
        }
    }
}

/// The client would connect without a proxy if it could not read the URL of one.
#[test]
fn nothing_is_sent_with_a_proxy_that_cannot_be_used() {
    let f = Fixture::new();
    let url = "http://127.0.0.1:{http}/srv.git";
    for (proxy, git_fails) in [
        ("ftp://{a}", true),
        ("HTTP://{a}", true),
        ("://{a}", true),
        ("http://{a}/path", true),
        ("http://{a}?query", true),
        ("127.0.0.1:0x1", true),
        ("127.0.0.1:65536", true),
        // git connects without a proxy.
        ("http://", false),
        // git sends these to the proxy.
        ("socks4://u:p@{a}", false),
        ("socks5://localhost/no/socket", true),
    ] {
        let config = format!("[http]\nproxy = {proxy}\n");
        let before = f.http.requests().len();
        let (own, output) = f.run(By::Own, "fetch", url, &config, &[]);
        assert!(!own.success && own.asked.is_empty(), "{proxy} {own:?}");
        assert!(output.contains("http.proxy"), "{proxy} {output}");
        assert_eq!(f.http.requests().len(), before, "{proxy}");
        let (git, _) = f.run(By::Git, "fetch --quiet origin", url, &config, &[]);
        assert_eq!(git.success, !git_fails, "git: {proxy}");
    }
}

#[test]
fn logins_in_the_url_are_sent() {
    let f = Fixture::new();
    for url in [HTTP, HTTPS] {
        for (proxy, method, success) in [
            ("http://u:p@{login}", "", true),
            ("u:p@{login}", "proxyAuthMethod = basic", true),
            ("http://%75:%70@{login}", "", true),
            ("socks5h://u:p@{login}", "", true),
            ("http://u:secret@{login}", "", false),
            ("http://{login}", "", false),
        ] {
            let config = format!("{TRUST}proxy = {proxy}\n{method}\n");
            let ended = f.same(url, &config, &[]);
            assert_eq!(ended.success, success, "{url} {proxy}");
            if success {
                assert_eq!(ended.login.as_deref(), Some("u:p"));
            }
        }
        let config = format!("{TRUST}proxy = u:secret@{{login}}\n");
        let (_, output) = f.run(By::Own, "fetch", url, &config, &[]);
        assert!(output.contains("Authentication("), "{output}");
        assert!(!output.contains("secret"), "{output}");
        // The client has no other method, and does not send the password with basic instead.
        let config = format!("{TRUST}proxy = u:p@{{login}}\nproxyAuthMethod = digest\n");
        let (own, output) = f.run(By::Own, "fetch", url, &config, &[]);
        assert!(!own.success && own.asked.is_empty());
        assert!(output.contains("Unsupported("), "{output}");
    }
}

/// Have helpers answer with `password`, and return what they were called with after `f`.
fn with_helper<T>(f: &Fixture, password: &str, run: impl FnOnce(&str) -> T) -> (T, String) {
    let log = f.dir.path().join("helper.log");
    std::fs::write(&log, "").expect("empty the log");
    let script = f.dir.path().join("helper.sh");
    let text = format!(
        "#!/bin/sh\n{{ echo \"action $1\"; cat; }} >> '{}'\n\
         [ \"$1\" != get ] || echo 'password={password}'\n",
        git::shell_path(&log)
    );
    std::fs::write(&script, text).expect("write helper");
    let config = format!(
        "[credential]\nhelper = {}\n",
        quoted(&git::credential_helper(&script))
    );
    let result = run(&config);
    let log = std::fs::read_to_string(&log).expect("read the log");
    // Each action, and what it was given, which git and gix write in another order.
    let mut calls: Vec<(&str, Vec<&str>)> = Vec::new();
    for line in log.lines() {
        if let Some(action) = line.strip_prefix("action ") {
            calls.push((action, Vec::new()));
        } else if !line.is_empty()
            && !line.starts_with("capability")
            && !line.starts_with("wwwauth")
            && let Some((_, given)) = calls.last_mut()
        {
            given.push(line);
        }
    }
    let mut log = String::new();
    for (action, mut given) in calls {
        given.sort_unstable();
        log.push_str(&format!("{action}\n"));
        for line in given {
            log.push_str(&format!("{line}\n"));
        }
    }
    (result, log)
}

fn quoted(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

#[test]
fn helpers_are_asked_for_a_missing_password() {
    let f = Fixture::new();
    let run = |by, url: &str, config: &str, password: &str, env: &[(&str, &str)]| {
        let operation = match by {
            By::Git => "fetch --quiet origin",
            By::Own => "fetch",
        };
        let env = [&[(OPTIONS, "helpers")], env].concat();
        let ((ended, output), log) = with_helper(&f, password, |helper| {
            let config = format!("{TRUST}{config}\n{helper}[credential]\nusername = x");
            f.run(by, operation, url, &config, &env)
        });
        (ended, log, output)
    };
    for (url, kind) in [(HTTP, "http"), (HTTPS, "https")] {
        for (password, success) in [("p", true), ("wrong", false)] {
            for basic in [true, false] {
                let what = format!("{kind} {password} {basic}");
                let method = if basic { "basic" } else { "anyauth" };
                let config = format!("proxy = u@{{login}}\nproxyAuthMethod = {method}");
                let (git, git_log, output) = run(By::Git, url, &config, password, &[]);
                assert_eq!(git.success, success, "git: {what} {output}");
                let (own, own_log, output) = run(By::Own, url, &config, password, &[]);
                assert_eq!(own, git, "{what} {output}");
                let host = f.login.address();
                let given =
                    format!("host={host}\npassword={password}\nprotocol=http\nusername=u\n");
                let mut expected = format!("get\nhost={host}\nprotocol=http\nusername=u\n");
                // git erases what a proxy refused only if it was asked for a tunnel. With any
                // method, the proxy may have wanted one that the client does not have.
                if success {
                    expected += &format!("store\n{given}");
                } else if kind == "https" && basic {
                    expected += &format!("erase\n{given}");
                }
                assert_eq!(own_log, expected, "{what}");
                if success || basic || kind == "http" {
                    assert_eq!(own_log, git_log, "{what}");
                }
            }
        }
    }
    // They are asked before it is known that the proxy is not used.
    let direct = "http://127.0.0.1:{http}/srv.git";
    let env = [("no_proxy", "127.0.0.1")];
    let (git, git_log, _) = run(By::Git, direct, "proxy = u@{login}", "p", &env);
    let (own, own_log, output) = run(By::Own, direct, "proxy = u@{login}", "p", &env);
    assert_eq!((&own, &own_log), (&git, &git_log), "{output}");
    assert!(own.success && own.asked.is_empty() && own_log.starts_with("get\n"));
    // What the settings have is not given to helpers.
    for (password, success) in [("p", true), ("wrong", false)] {
        let config = format!("proxy = u:{password}@{{login}}\nproxyAuthMethod = basic");
        let (own, log, output) = run(By::Own, HTTPS, &config, "p", &[]);
        assert_eq!((own.success, log.as_str()), (success, ""), "{output}");
    }
}

/// A callback that does not look at the URL would give the proxy what is for the remote.
#[test]
fn callbacks_are_not_asked_about_proxies() {
    let f = Fixture::new();
    let config = format!("{TRUST}proxy = u@{{login}}\n");
    for options in ["", "callback", "helpers"] {
        let env = [(OPTIONS, options)];
        let (own, output) = f.run(By::Own, "fetch", HTTPS, &config, &env);
        assert!(!own.success && own.asked.is_empty(), "{options} {own:?}");
        assert!(output.contains("Authentication("), "{options} {output}");
        assert!(!output.contains(CALLED), "{options}");
    }
}

#[test]
fn redirects_go_through_the_proxy_of_where_they_lead() {
    let f = Fixture::new();
    let redirect = |server: &Server, path: &str, to: &str| {
        server.redirect(
            path,
            Redirect {
                status: 302,
                to: f.fill(to),
                exact: false,
                methods: Vec::new(),
            },
        );
    };
    redirect(&f.http, "secure.git", HTTPS);
    redirect(&f.http, "other.git", "http://other.invalid:{http}/srv.git");
    let url = "http://127.0.0.1:{http}/secure.git";
    for (variables, success, asked) in [
        (&[][..], true, &[][..]),
        (
            &[("https_proxy", "{a}")],
            true,
            &["a CONNECT localhost:https"],
        ),
        // An empty variable is as good as none for curl, but for git it means no proxy at all.
        (&[("https_proxy", "{a}"), ("http_proxy", "")], true, &[]),
        (
            &[("https_proxy", "{a}"), ("no_proxy", "localhost")],
            true,
            &[],
        ),
        (
            &[("all_proxy", "{b}"), ("no_proxy", "127.0.0.1")],
            true,
            &["b CONNECT localhost:https"],
        ),
        (
            &[("http_proxy", "{b}"), ("https_proxy", "{a}")],
            true,
            &["b GET 127.0.0.1:http", "b CONNECT localhost:https"],
        ),
        (&[("https_proxy", "ftp://{a}")], false, &[]),
    ] {
        let ended = f.same(url, TRUST, variables);
        assert_eq!(
            (ended.success, ended.asked.as_slice()),
            (
                success,
                asked
                    .iter()
                    .map(|what| (*what).to_owned())
                    .collect::<Vec<_>>()
                    .as_slice()
            ),
            "{variables:?}"
        );
    }
    let (_, output) = f.run(
        By::Own,
        "fetch",
        url,
        TRUST,
        &[("https_proxy", "ftp://{a}")],
    );
    assert!(output.contains("https_proxy"), "{output}");
    let env = [
        ("https_proxy", "u:p@{login}"),
        ("GIT_HTTP_PROXY_AUTHMETHOD", "digest"),
    ];
    let (own, output) = f.run(By::Own, "fetch", url, TRUST, &env);
    assert!(!own.success && own.asked.is_empty());
    assert!(output.contains("GIT_HTTP_PROXY_AUTHMETHOD"), "{output}");
    // The login for the proxy is sent again for another host.
    let config = "[http]\nproxy = u:p@{login}";
    let url = "http://r.invalid:{http}/other.git";
    let ended = f.same(url, config, &[]);
    assert!(ended.success, "{ended:?}");
}

/// The client has one set of settings for the remote and the proxy.
#[test]
fn settings_of_tls_are_refused_with_a_proxy_over_tls() {
    let f = Fixture::new();
    let proxy = "[http]\nproxy = https://{tls}\n";
    let direct = "http://127.0.0.1:{http}/srv.git";
    for (url, config, env, success) in [
        // The application has the client trust the CA.
        (HTTPS, proxy.to_owned(), &[(OPTIONS, "trust")][..], true),
        (HTTP, proxy.to_owned(), &[(OPTIONS, "trust")], true),
        (
            HTTPS,
            format!("{proxy}sslVerify = false"),
            &[(OPTIONS, "trust")],
            false,
        ),
        (
            HTTPS,
            format!("{proxy}sslVerify = false"),
            &[(OPTIONS, "trust skip-tls")],
            true,
        ),
        (
            HTTPS,
            format!("{proxy}proxySSLCAInfo = {{ca}}"),
            &[(OPTIONS, "trust skip-tls")],
            false,
        ),
        // Without a tunnel, the settings are for no connection. The proxy is verified.
        (
            HTTP,
            format!("{proxy}sslVerify = false"),
            &[(OPTIONS, "trust")],
            true,
        ),
        (HTTP, format!("{proxy}sslVerify = false"), &[], false),
        // The proxy is not for this host.
        (
            HTTPS,
            format!("{proxy}{TRUST}"),
            &[("no_proxy", "localhost")],
            true,
        ),
        // The client connects to 127.0.0.1, for which the proxy is.
        (
            "https://127.1:{https}/srv.git",
            format!("{proxy}sslVerify = false"),
            &[("no_proxy", "127.1")],
            false,
        ),
        // The client would not verify the proxy that the application names.
        (
            HTTPS,
            "[http]\nsslVerify = false".to_owned(),
            &[(OPTIONS, "proxy=https://{tls}")],
            false,
        ),
        (direct, "[http]\nsslVerify = false".to_owned(), &[], true),
    ] {
        let (own, output) = f.run(By::Own, "fetch", url, &config, env);
        assert_eq!(own.success, success, "{url} {config} {env:?} {output}");
        let through = success && config.contains("{tls}") && !config.contains("{ca}");
        assert_eq!(!own.asked.is_empty(), through, "{url} {config} {env:?}");
    }
    // git has other settings for the proxy.
    let config = format!("{proxy}proxySSLCAInfo = {{ca}}\nsslCAInfo = {{ca}}");
    let (git, output) = f.run(By::Git, "fetch --quiet origin", HTTPS, &config, &[]);
    assert!(git.success && !git.asked.is_empty(), "{output}");
}

#[test]
fn every_operation_uses_the_proxy_of_its_remote() {
    let f = Fixture::new();
    let config = "[remote \"origin\"]\nproxy = {a}\n";
    let direct = "http://127.0.0.1:{http}/srv.git";
    for (git, own) in [
        ("fetch --quiet origin", "fetch"),
        ("pull --quiet --ff-only", "pull"),
        ("push --quiet origin :refs/heads/gone", "push origin"),
    ] {
        let (git, _) = f.run(By::Git, git, HTTP, config, &[]);
        let (ended, output) = f.run(By::Own, own, HTTP, config, &[]);
        assert!(!ended.asked.is_empty(), "{own} {output}");
        assert_eq!(ended.asked[0], git.asked[0], "{own}");
        let env = [(OPTIONS, "proxy=")];
        let before = f.http.requests().len();
        let (skipped, output) = f.run(By::Own, own, direct, config, &env);
        assert!(skipped.asked.is_empty(), "{own} {output}");
        assert!(f.http.requests().len() > before, "{own} {output}");
        // The repository of the server does not take pushes over http without a user.
        if own == "fetch" {
            assert!(ended.success && git.success, "{own} {output}");
        }
    }
    // A URL is the name of a remote too, as it is given, not as it is rewritten.
    let given = "http://given.invalid/srv.git";
    let config = format!(
        "[remote \"origin\"]\nproxy = {{a}}\n[remote \"{given}\"]\nproxy = {{b}}\n\
         [url \"http://r.invalid:{{http}}/\"]\ninsteadOf = http://given.invalid/\n\
         [remote \"{HTTP}\"]\nproxy = {{c}}\n"
    );
    for (git, own) in [
        (format!("push --quiet {given} :refs/heads/gone"), "push"),
        (format!("fetch --quiet {given} main"), "fetch"),
    ] {
        let (git, output) = f.run(By::Git, &git, HTTP, &config, &[]);
        assert_eq!(git.asked[0], "b GET r.invalid:http", "{output}");
        let (own, output) = f.run(By::Own, &format!("{own} {given}"), HTTP, &config, &[]);
        assert_eq!(own.asked[0], "b GET r.invalid:http", "{output}");
    }

    // Nothing is sent to the first URL if the proxy for the second cannot be used.
    let config = format!(
        "[remote \"origin\"]\npushurl = {HTTP}\npushurl = http://second.invalid/srv.git\n\
         [http]\nproxy = {{a}}\n[http \"http://second.invalid\"]\nproxy = ftp://{{b}}\n"
    );
    let (own, output) = f.run(By::Own, "push origin", HTTP, &config, &[]);
    assert!(!own.success && own.asked.is_empty(), "{own:?} {output}");
    assert!(output.contains("http.proxy has a scheme"), "{output}");

    let given = [
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "http.proxy"),
        ("GIT_CONFIG_VALUE_0", "{a}"),
        (OPTIONS, "proxy="),
    ];
    let (own, output) = f.run(By::Own, &format!("clone {direct}"), HTTP, "", &given);
    assert!(own.success && own.asked.is_empty(), "{own:?} {output}");
    remove(&f.client.path.join("cloned"));
    for by in [By::Git, By::Own] {
        let env = [
            ("GIT_CONFIG_COUNT", "2"),
            ("GIT_CONFIG_KEY_0", "remote.origin.proxy"),
            ("GIT_CONFIG_VALUE_0", "{b}"),
            ("GIT_CONFIG_KEY_1", "http.proxy"),
            ("GIT_CONFIG_VALUE_1", "{c}"),
        ];
        let operation = match by {
            By::Git => format!("clone --quiet {HTTP} cloned"),
            By::Own => format!("clone {HTTP}"),
        };
        let (ended, output) = f.run(by, &operation, HTTP, "", &env);
        assert!(ended.success, "{by:?} {output}");
        assert!(ended.asked[0].starts_with("b "), "{by:?} {ended:?}");
        remove(&f.client.path.join("cloned"));
    }
}

fn remove(dir: &Path) {
    std::fs::remove_dir_all(dir).expect("remove the clone");
}

#[test]
fn applications_can_choose_the_proxy() {
    let f = Fixture::new();
    let config = "[http]\nproxy = {b}\n[remote \"origin\"]\nproxy = {a}\n";
    let direct = "http://127.0.0.1:{http}/srv.git";
    for (env, expected) in [
        (&[(OVERRIDES, "remote.origin.proxy={c}")][..], Some("c")),
        (&[(OVERRIDES, "remote.origin.proxy=")], None),
        (&[("no_proxy", "*")], None),
        (
            &[("no_proxy", "*"), (OVERRIDES, "gitoxide.http.noProxy=")],
            Some("a"),
        ),
        // What the application says counts more than variables and settings.
        (&[(OPTIONS, "proxy="), ("http_proxy", "http://{c}")], None),
        (&[(OPTIONS, "proxy=http://{c}")], Some("c")),
    ] {
        let (own, output) = f.run(By::Own, "fetch", direct, config, env);
        assert!(own.success, "{env:?} {output}");
        let asked = own.asked.first().map(|what| &what[..1]);
        assert_eq!(asked, expected, "{env:?}");
    }
    let url = f.fill(direct);
    let overridden = format!("http.{url}.proxy={{c}}");
    let env = [(OVERRIDES, overridden.as_str())];
    let config = "[http]\nproxy = {b}\n";
    let (own, output) = f.run(By::Own, &format!("push {url}"), direct, config, &env);
    assert!(own.asked[0].starts_with("c "), "{own:?} {output}");
}

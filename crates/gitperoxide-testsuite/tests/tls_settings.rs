//! git's settings of TLS (`http.ssl*`) and the variables that take their place.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;

use gitperoxide::{clone, fetch, gix, push};
use gitperoxide_testsuite::clone::{clone as clone_to, git_clone};
use gitperoxide_testsuite::driver::{Mode, Remote, run_gitperoxide};
use gitperoxide_testsuite::fetch::{Repo, fetch, git_fetch};
use gitperoxide_testsuite::git::{self, Format};
use gitperoxide_testsuite::pull::{git_pull, pull};
use gitperoxide_testsuite::server::{OnFetch, Redirect, Server};
use gitperoxide_testsuite::tls::{self, ServerOptions, TestCa};

const TRACKING: &str = "refs/remotes/origin/main";

/// The server a client fetches from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Usual,
    /// With a certificate for another name.
    OtherName,
    /// Which asks for a client certificate.
    ClientCertificates,
    Tls12,
    Tls13,
    /// Without TLS.
    Plain,
}

struct Fixture {
    dir: tempfile::TempDir,
    srv: Repo,
    server: Server,
    client: Repo,
    ca: TestCa,
}

impl Fixture {
    /// A client whose `origin` is a server of `kind` with a certificate of `tls/ca.crt`, and
    /// files for settings in `tls` in its worktree.
    fn new(kind: Kind) -> Fixture {
        let dir = tempfile::tempdir().expect("create temporary directory");
        let root = dir.path().join("root");
        let srv = Repo::init(&root.join("srv.git"), Format::Sha1, true);
        srv.commit("refs/heads/main", "c1");
        let client = Repo::init(&dir.path().join("client"), Format::Sha1, false);
        let ca = write_files(&client.path.join("tls"));
        let options = ServerOptions {
            other_name: kind == Kind::OtherName,
            client_certificates: kind == Kind::ClientCertificates,
            version: match kind {
                Kind::Tls12 => Some(&rustls::version::TLS12),
                Kind::Tls13 => Some(&rustls::version::TLS13),
                _ => None,
            },
        };
        let server = match kind {
            Kind::Plain => Server::start(&root),
            _ => Server::start_tls_with(&root, &ca, &options),
        };
        client.configure(&format!(
            "[remote \"origin\"]\nurl = {}\nfetch = +refs/heads/*:refs/remotes/origin/*\n\
             [branch \"main\"]\nremote = origin\nmerge = refs/heads/main\n",
            server.url("srv.git")
        ));
        // Git for Windows uses schannel by default, which checks the revocation status of the test
        // CA and fails.
        if cfg!(windows) {
            client.configure("[http]\nsslBackend = openssl\n");
        }
        Fixture {
            dir,
            srv,
            server,
            client,
            ca,
        }
    }

    /// Run `f` with `text` added to the configuration, as if nothing had been fetched, and without
    /// either after that.
    fn with<T>(&self, text: &str, f: impl FnOnce(&Fixture) -> T) -> T {
        let path = self.client.git_dir.join("config");
        let before = std::fs::read(&path).expect("read the configuration");
        self.configure(text);
        let result = f(self);
        std::fs::write(&path, before).expect("restore the configuration");
        std::fs::remove_file(self.client.git_dir.join(TRACKING)).ok();
        result
    }

    /// Append `text` to the configuration, with `{url}` for the address of the server.
    fn configure(&self, text: &str) {
        let url = self.server.url("");
        self.client.configure(&format!(
            "{}\n",
            text.replace("{url}", url.trim_end_matches('/'))
        ));
    }

    fn fetched(&self) -> bool {
        git::loose_ref(&self.client.git_dir, TRACKING).is_some()
    }

    fn git(&self) -> bool {
        let (success, _) = git_fetch(&self.client.path, &[], "origin");
        assert_eq!(success, self.fetched());
        success
    }

    fn own(
        &self,
        configure: impl FnOnce(fetch::Prepare<'_>) -> fetch::Prepare<'_>,
    ) -> Result<fetch::Outcome, fetch::Error> {
        let result = fetch(&self.client.path, "origin", configure);
        assert_eq!(result.is_ok(), self.fetched(), "{result:?}");
        result
    }

    /// Fetch in a process with the variables `env`, with git or gitperoxide.
    fn in_process(&self, own: bool, env: &[(&str, &str)]) -> bool {
        self.output_of_process(own, env).status.success()
    }

    /// As [`Fixture::in_process()`], with what the process wrote.
    fn output_of_process(&self, own: bool, env: &[(&str, &str)]) -> std::process::Output {
        let mut cmd = if own {
            let mut cmd = Command::new(std::env::current_exe().expect("this program"));
            cmd.args(["--exact", "fetch_in_a_process", "--nocapture"]);
            cmd.env(CHILD, "1");
            cmd
        } else {
            let mut cmd = Command::new("git");
            cmd.args(["fetch", "--quiet", "origin"]);
            cmd
        };
        git::isolate(&mut cmd);
        let out = cmd
            .current_dir(&self.client.path)
            // gitperoxide refuses the form of the date.
            .env_remove("GIT_COMMITTER_DATE")
            .envs(env.iter().copied())
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run the process");
        assert_eq!(
            out.status.success(),
            self.fetched(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }
}

/// Write files for the settings of TLS to `dir`, and return the CA in `ca.crt`. Keys do not have a
/// name that says so, as they are for tests only.
fn write_files(dir: &Path) -> TestCa {
    std::fs::create_dir(dir).expect("create directory");
    let ca = TestCa::new(dir);
    let other = TestCa::other(dir);
    let write = |name: &str, content: &str| {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("create directory");
        std::fs::write(path, content).expect("write file");
    };
    write("both.crt", &format!("{}{}", other.pem(), ca.pem()));
    write("empty", "");
    let broken = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
    write("broken", broken);
    write(&format!("hashed/{}", ca.hashed_name()), ca.pem());
    write("named/ca.crt", ca.pem());
    write(&format!("others/{}", other.hashed_name()), other.pem());
    let (certificate, key) = ca.client_certificate();
    write("client.crt", &certificate);
    write("client.pk", &key);
    write("client.both", &format!("{key}{certificate}"));
    write("mismatch.pk", &ca.client_certificate().1);
    ca
}

const CHILD: &str = "GITPEROXIDE_TEST_FETCH";

/// Not a test of its own: what [`Fixture::in_process()`] runs, which fails if the operation does.
#[test]
fn fetch_in_a_process() {
    let Some(kind) = std::env::var_os(CHILD) else {
        return;
    };
    if kind != "no provider" {
        tls::install_crypto_provider();
    }
    let interrupt = AtomicBool::new(false);
    if let Ok(url) = std::env::var(CLONE_URL) {
        clone::prepare(url.as_str().into(), "cloned")
            .execute(&mut gix::progress::Discard, &interrupt)
            .expect("clone");
        return;
    }
    let path = std::env::var_os(REPOSITORY).unwrap_or_else(|| ".".into());
    let mut repo = gix::open(PathBuf::from(path)).expect("open repository");
    if let Ok(setting) = std::env::var(WRITTEN) {
        let (key, value) = setting.split_once('=').expect("a key and a value");
        repo.config_snapshot_mut()
            .set_raw_value(key, value)
            .expect("write to the snapshot");
    }
    fetch::prepare(&repo, "origin".into())
        .execute(&mut gix::progress::Discard, &interrupt)
        .expect("fetch");
}

/// For [`fetch_in_a_process()`]: the URL to clone to `cloned`, instead of fetching.
const CLONE_URL: &str = "GITPEROXIDE_TEST_CLONE";

/// For [`fetch_in_a_process()`]: the repository, instead of the one at the current directory.
const REPOSITORY: &str = "GITPEROXIDE_TEST_REPOSITORY";

/// For [`fetch_in_a_process()`]: a `<key>=<value>` to write to the snapshot of the configuration.
const WRITTEN: &str = "GITPEROXIDE_TEST_WRITTEN";

/// The fixtures of several cases, one for each kind of server.
#[derive(Default)]
struct Fixtures(Vec<(Kind, Fixture)>);

impl Fixtures {
    fn get(&mut self, kind: Kind) -> &Fixture {
        let i = self.0.iter().position(|(other, _)| *other == kind);
        let i = i.unwrap_or_else(|| {
            self.0.push((kind, Fixture::new(kind)));
            self.0.len() - 1
        });
        &self.0[i].1
    }
}

/// Each of `cases`, a kind of server, settings and whether a fetch succeeds, is the same with git.
fn compare(cases: &[(Kind, &str, bool)]) {
    let mut fixtures = Fixtures::default();
    for (kind, config, expected) in cases {
        let f = fixtures.get(*kind);
        if !GIT_WITHOUT_TLS13 || !config.contains("tlsv1.3") {
            let success = f.with(config, Fixture::git);
            assert_eq!(success, *expected, "git: {kind:?} {config}");
        }
        let result = f.with(config, |f| f.own(|prepare| prepare));
        assert_eq!(result.is_ok(), *expected, "{kind:?} {config}: {result:?}");
    }
}

/// The curl of macOS does not have TLS 1.3, and git fails with `http.sslVersion=tlsv1.3`.
const GIT_WITHOUT_TLS13: bool = cfg!(target_os = "macos");

#[test]
fn authorities_are_those_of_the_settings() {
    use Kind::{OtherName, Plain, Usual};
    compare(&[
        (Usual, "", false),
        // Relative paths start at the top of the worktree.
        (Usual, "[http]\nsslCAInfo = tls/ca.crt", true),
        (Usual, "[http]\nsslCAInfo = tls/both.crt", true),
        (Usual, "[http]\nsslCAInfo = tls/other.crt", false),
        (OtherName, "[http]\nsslCAInfo = tls/ca.crt", false),
        (Usual, "[http]\nsslCAInfo = tls/missing", false),
        (Usual, "[http]\nsslCAInfo = tls/empty", false),
        (Usual, "[http]\nsslCAInfo = tls/broken", false),
        (Usual, "[http]\nsslCAInfo = ", false),
        (Usual, "[http]\nsslCAInfo = :(optional)tls/ca.crt", true),
        (
            Usual,
            "[http]\nsslCAInfo = tls/ca.crt\nsslCAInfo = :(optional)tls/missing",
            false,
        ),
        // The most specific section counts.
        (
            Usual,
            "[http \"{url}\"]\nsslCAInfo = tls/ca.crt\n[http]\nsslCAInfo = tls/missing",
            true,
        ),
        (
            Usual,
            "[http]\nsslCAInfo = tls/ca.crt\n[http \"{url}\"]\nsslCAInfo = tls/other.crt",
            false,
        ),
        (Usual, "[http]\nsslCAPath = tls/hashed", true),
        // OpenSSL does not find files by another name.
        (Usual, "[http]\nsslCAPath = tls/named", false),
        (Usual, "[http]\nsslCAPath = tls/missing", false),
        (
            Usual,
            "[http]\nsslCAInfo = tls/other.crt\nsslCAPath = tls/hashed",
            true,
        ),
        (
            Usual,
            "[http]\nsslCAInfo = tls/ca.crt\nsslCAPath = tls/missing",
            true,
        ),
        // Without TLS, the files are not read.
        (Plain, "[http]\nsslCAInfo = tls/missing", true),
        (Plain, "[http]\nsslCert = tls/missing", true),
    ]);
}

#[test]
fn verification_can_be_turned_off() {
    use Kind::{OtherName, Usual};
    compare(&[
        (Usual, "[http]\nsslVerify = false", true),
        (OtherName, "[http]\nsslVerify = false", true),
        (
            Usual,
            "[http]\nsslVerify = false\nsslCAInfo = tls/missing",
            true,
        ),
        (Usual, "[http \"{url}\"]\nsslVerify = false", true),
        (
            Usual,
            "[http \"https://h.example\"]\nsslVerify = false",
            false,
        ),
        (
            Usual,
            "[http]\nsslVerify = false\n[http \"{url}\"]\nsslVerify = true",
            false,
        ),
    ]);
    // The application can turn it on again.
    let f = Fixture::new(OtherName);
    f.configure("[http]\nsslVerify = false");
    f.own(|prepare| {
        prepare.with_http_client(Box::new(|builder| {
            Ok(builder.tls_danger_accept_invalid_certs(false))
        }))
    })
    .expect_err("the name is verified");
}

#[test]
fn clients_identify_themselves() {
    use Kind::{ClientCertificates, Usual};
    let ca = "[http]\nsslCAInfo = tls/ca.crt\n";
    let cases: Vec<(Kind, String, bool)> = [
        (ClientCertificates, "", false),
        (
            ClientCertificates,
            "sslCert = tls/client.crt\nsslKey = tls/client.pk",
            true,
        ),
        (ClientCertificates, "sslCert = tls/client.both", true),
        (ClientCertificates, "sslKey = tls/client.pk", false),
        // These fail although the server does not ask for a certificate.
        (Usual, "sslCert = tls/client.crt", false),
        (Usual, "sslCert = tls/missing", false),
        (Usual, "sslCert = ", false),
        (
            Usual,
            "sslCert = tls/client.crt\nsslKey = tls/mismatch.pk",
            false,
        ),
        (Usual, "sslKey = tls/missing", true),
    ]
    .into_iter()
    .map(|(kind, text, expected)| (kind, format!("{ca}{text}"), expected))
    .collect();
    let cases: Vec<(Kind, &str, bool)> = cases
        .iter()
        .map(|(kind, text, expected)| (*kind, text.as_str(), *expected))
        .collect();
    compare(&cases);
}

#[test]
fn the_version_is_a_lower_limit() {
    use Kind::{Tls12, Tls13};
    let config = |version: &str| format!("[http]\nsslCAInfo = tls/ca.crt\nsslVersion = {version}");
    compare(&[
        (Tls12, &config("tlsv1.3"), false),
        (Tls13, &config("tlsv1.3"), true),
        (Tls12, &config("tlsv1.2"), true),
        (Tls12, &config("tlsv1.0"), true),
        (Tls12, &config("unknown"), true),
        (
            Tls12,
            "[http]\nsslCAInfo = tls/ca.crt\nversion = HTTP/1.1",
            true,
        ),
    ]);
}

#[test]
fn variables_count_more_than_settings() {
    let good = "[http \"{url}\"]\nsslCAInfo = tls/ca.crt";
    let bad = "[http \"{url}\"]\nsslCAInfo = tls/other.crt";
    let client = [
        ("GIT_SSL_CERT", "tls/client.crt"),
        ("GIT_SSL_KEY", "tls/client.pk"),
    ];
    let count = [
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "http.sslCAInfo"),
        ("GIT_CONFIG_VALUE_0", "tls/ca.crt"),
    ];
    type Case<'a> = (Kind, &'a str, &'a [(&'a str, &'a str)], bool);
    let cases: &[Case<'_>] = &[
        (Kind::Usual, bad, &[("GIT_SSL_CAINFO", "tls/ca.crt")], true),
        (
            Kind::Usual,
            good,
            &[("GIT_SSL_CAINFO", "tls/other.crt")],
            false,
        ),
        (Kind::Usual, good, &[("GIT_SSL_CAINFO", "")], false),
        (Kind::Usual, "", &[("GIT_SSL_CAPATH", "tls/hashed")], true),
        // This is configuration, less specific than the section for the URL.
        (Kind::Usual, "", &count, true),
        (Kind::Usual, bad, &count, false),
        (Kind::ClientCertificates, good, &client, true),
        (Kind::Usual, good, &[("GIT_SSL_CERT", "tls/missing")], false),
        (Kind::Tls12, good, &[("GIT_SSL_VERSION", "tlsv1.3")], false),
        (
            Kind::Tls12,
            &format!("{good}\nsslVersion = tlsv1.3"),
            &[("GIT_SSL_VERSION", "")],
            true,
        ),
        (Kind::OtherName, "", &[("GIT_SSL_NO_VERIFY", "1")], true),
        // Its value does not matter.
        (Kind::OtherName, "", &[("GIT_SSL_NO_VERIFY", "false")], true),
        (Kind::OtherName, "", &[("GIT_SSL_NO_VERIFY", "")], true),
        (
            Kind::OtherName,
            "[http \"{url}\"]\nsslVerify = true",
            &[("GIT_SSL_NO_VERIFY", "1")],
            true,
        ),
    ];
    let mut fixtures = Fixtures::default();
    for (kind, config, env, expected) in cases {
        let needs_tls13 = env.contains(&("GIT_SSL_VERSION", "tlsv1.3"));
        for own in [false, true] {
            if !own && GIT_WITHOUT_TLS13 && needs_tls13 {
                continue;
            }
            let success = fixtures.get(*kind).with(config, |f| f.in_process(own, env));
            assert_eq!(success, *expected, "{own} {config} {env:?}");
        }
    }
}

#[test]
fn an_override_counts_more_than_the_variable() {
    let f = Fixture::new(Kind::Usual);
    let fetch_with = |value: &str| {
        tls::install_crypto_provider();
        let options = gix::open::Options::isolated()
            .config_overrides([format!("gitoxide.http.sslNoVerify={value}")]);
        let repo = gix::open_opts(&f.client.path, options).expect("open repository");
        fetch::prepare(&repo, "origin".into())
            .execute(&mut gix::progress::Discard, &AtomicBool::new(false))
    };
    fetch_with("false").expect_err("verification stays on");
    let err = fetch_with("maybe").expect_err("no boolean");
    assert!(matches!(err, fetch::Error::Configure(_)), "{err:?}");
    fetch_with("true").expect("verification is off");
    // A file cannot say so, as git does not know the setting.
    let f = Fixture::new(Kind::Usual);
    f.configure("[gitoxide \"http\"]\nsslNoVerify = true");
    f.own(|prepare| prepare).expect_err("verification stays on");
}

/// The messages of an error and its sources.
fn messages(err: &dyn std::error::Error) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(err) = source {
        text.push_str(&format!(": {err}"));
        source = err.source();
    }
    text
}

#[test]
fn failures_name_the_setting_before_connecting() {
    let encrypted = "-----BEGIN ENCRYPTED PRIVATE KEY-----\nc2VjcmV0\n\
                     -----END ENCRYPTED PRIVATE KEY-----\n";
    let f = Fixture::new(Kind::Usual);
    std::fs::write(f.client.path.join("tls/encrypted"), encrypted).expect("write file");
    let identity = "[http]\nsslCert = tls/client.crt\nsslKey = tls/client.pk\n";
    for (config, unsupported, names) in [
        (
            "[http]\nsslCAInfo = tls/missing",
            false,
            &["http.sslCAInfo", "missing"][..],
        ),
        ("[http]\nsslCAInfo = tls/broken", false, &["http.sslCAInfo"]),
        ("[http]\nsslCAPath = ", false, &["http.sslCAPath"]),
        (
            "[http]\nsslCert = tls/client.crt",
            false,
            &["http.sslCert", "client.crt"],
        ),
        (
            "[http]\nsslCert = tls/client.crt\nsslKey = tls/mismatch.pk",
            false,
            &["http.sslCert"],
        ),
        (
            "[http]\nsslCert = tls/client.crt\nsslKey = tls/encrypted",
            true,
            &["http.sslKey", "encrypted"],
        ),
        (
            &format!("{identity}sslCertType = DER"),
            true,
            &["http.sslCertType"],
        ),
        (
            &format!("{identity}sslCertPasswordProtected"),
            true,
            &["http.sslCertPasswordProtected"],
        ),
        (
            "[http]\npinnedPubkey = sha256//AAAA",
            true,
            &["http.pinnedPubkey"],
        ),
        (
            "[http]\nsslCAInfo = %(prefix)/ca",
            true,
            &["http.sslCAInfo"],
        ),
        (
            "[http]\ncurloptResolve = h.example:443:127.0.0.1",
            true,
            &["http.curloptResolve"],
        ),
    ] {
        let result = f.with(config, |f| f.own(|prepare| prepare));
        let err = result.expect_err("refused");
        match unsupported {
            true => assert!(
                matches!(err, fetch::Error::Unsupported(_)),
                "{config}: {err:?}"
            ),
            false => assert!(
                matches!(err, fetch::Error::Configure(_)),
                "{config}: {err:?}"
            ),
        }
        let text = messages(&err);
        for name in names {
            assert!(text.contains(name), "{config}: {text}");
        }
        // No content of a file.
        let key = std::fs::read_to_string(f.client.path.join("tls/client.pk")).expect("read");
        let secret = key.lines().nth(1).expect("a line of the key");
        for text in [text, format!("{err:?}")] {
            assert!(
                !text.contains(secret) && !text.contains("c2VjcmV0"),
                "{text}"
            );
        }
        assert_eq!(f.server.requests().len(), 0, "{config}");
    }
    // An empty value takes back a host's address.
    let f = Fixture::new(Kind::Usual);
    f.configure(
        "[http]\nsslCAInfo = tls/ca.crt\ncurloptResolve = h.example:443:127.0.0.1\n\
         [http \"{url}\"]\ncurloptResolve = ",
    );
    f.own(|prepare| prepare).expect("nothing is left to refuse");
}

#[test]
#[cfg(not(windows))]
fn schannel_is_for_windows() {
    for kind in [Kind::Usual, Kind::Plain] {
        compare(&[(
            kind,
            "[http]\nsslVerify = false\nsslBackend = schannel",
            false,
        )]);
    }
}

#[test]
fn redirects_to_https_need_settings_that_can_be_followed() {
    let redirected = |config: &str| {
        let f = Fixture::new(Kind::Plain);
        let secure = Server::start_tls(&f.dir.path().join("root"), &f.ca);
        f.server.redirect(
            "old.git",
            Redirect {
                status: 302,
                to: secure.url("srv.git"),
                exact: false,
                methods: vec!["GET".into()],
            },
        );
        let url = f.server.url("old.git");
        f.client.git(&["config", "remote.origin.url", &url]);
        f.configure(config);
        (f, secure)
    };
    for (config, expected) in [
        ("[http]\nsslCAInfo = tls/ca.crt", true),
        ("[http]\nsslCAInfo = tls/missing", false),
        ("[http]\npinnedPubkey = sha256//AAAA", false),
    ] {
        let (f, _secure) = redirected(config);
        assert_eq!(f.git(), expected, "{config}");
        let (f, secure) = redirected(config);
        let result = f.own(|prepare| prepare);
        assert_eq!(result.is_ok(), expected, "{config}: {result:?}");
        if let Err(err) = result {
            assert!(matches!(err, fetch::Error::Handshake(_)), "{err:?}");
            let setting = if config.contains("pinned") {
                "http.pinnedPubkey"
            } else {
                "http.sslCAInfo"
            };
            assert!(messages(&err).contains(setting), "{}", messages(&err));
            assert_eq!(secure.requests().len(), 0);
        }
    }
}

#[test]
fn applications_choose_their_own_certificates() {
    let other = |f: &Fixture| tls::client_trusting(&f.client.path.join("tls/other.crt"));
    let f = Fixture::new(Kind::Usual);
    f.configure("[http]\nsslCAInfo = tls/ca.crt");
    let pinned = other(&f);
    f.own(|prepare| prepare.skip_tls_settings(true).with_http_client(pinned))
        .expect_err("only the application's CA is trusted");
    // Without skipping, those of the settings are trusted too.
    let pinned = other(&f);
    f.own(|prepare| prepare.with_http_client(pinned))
        .expect("the CA of the settings is trusted");

    // What is refused otherwise is passed over.
    for config in [
        "[http]\nsslCAInfo = tls/missing",
        "[http]\npinnedPubkey = sha256//AAAA",
        "[http]\nsslCert = tls/missing",
        "[http]\nsslBackend = schannel",
    ] {
        let f = Fixture::new(Kind::Usual);
        f.configure(config);
        let own = tls::client_trusting(f.ca.ca_file());
        f.own(|prepare| prepare.skip_tls_settings(true).with_http_client(own))
            .unwrap_or_else(|err| panic!("{config}: {err:?}"));
    }
    // But not the address to connect to, which is not about TLS.
    let f = Fixture::new(Kind::Plain);
    f.configure("[http]\ncurloptResolve = h.example:80:127.0.0.1");
    let err = f
        .own(|prepare| prepare.skip_tls_settings(true))
        .expect_err("refused");
    assert!(matches!(err, fetch::Error::Unsupported(_)), "{err:?}");
}

fn update(id: &str) -> push::Update {
    push::Update {
        local: Some(gix::ObjectId::from_hex(id.as_bytes()).expect("valid id")),
        remote_ref: "refs/heads/pushed".try_into().expect("valid ref name"),
        expect: push::Expect::FastForward,
    }
}

#[test]
fn pushes_follow_the_settings() {
    for (config, expected) in [
        ("", false),
        ("[http]\nsslCAInfo = tls/ca.crt", true),
        ("[http]\nsslCAInfo = tls/missing", false),
    ] {
        let run = |own: bool| {
            let f = Fixture::new(Kind::Usual);
            f.configure(config);
            let id = f.client.commit("refs/heads/main", "c2");
            let success = if own {
                let origin = Remote::Named("origin".into());
                let discard = &mut gix::progress::Discard;
                run_gitperoxide(&f.client.path, &origin, vec![update(&id)], |p| p, discard).is_ok()
            } else {
                let refspec = format!("{id}:refs/heads/pushed");
                git::output(&f.client.path, &["push", "origin", &refspec])
                    .status
                    .success()
            };
            let pushed = git::rev_parse(&f.srv.path, "refs/heads/pushed");
            assert_eq!(pushed, success.then_some(id));
            success
        };
        assert_eq!((run(false), run(true)), (expected, expected), "{config}");
    }
}

/// The settings of every URL are checked before anything is sent, where git sends to the first.
#[test]
fn pushes_check_the_settings_of_every_url_first() {
    let f = Fixture::new(Kind::Usual);
    let second = Server::start_tls(&f.dir.path().join("root"), &f.ca);
    f.configure(&format!(
        "[remote \"origin\"]\npushurl = {}\npushurl = {}\n[http]\nsslCAInfo = tls/ca.crt\n\
         [http \"{}\"]\nsslCAInfo = tls/missing",
        f.server.url("srv.git"),
        second.url("srv.git"),
        second.url("srv.git"),
    ));
    let id = f.client.commit("refs/heads/main", "c2");
    let origin = Remote::Named("origin".into());
    let push = |configure: fn(push::Prepare<'_>) -> push::Prepare<'_>| {
        let discard = &mut gix::progress::Discard;
        run_gitperoxide(
            &f.client.path,
            &origin,
            vec![update(&id)],
            configure,
            discard,
        )
    };
    let failure = push(|prepare| prepare).expect_err("the second has no CA");
    assert!(
        matches!(*failure.error, push::Error::Configure(_)),
        "{failure:?}"
    );
    assert_eq!(f.server.requests().len(), 0);
}

#[test]
fn pushes_can_skip_the_settings() {
    let f = Fixture::new(Kind::Usual);
    f.configure("[http]\nsslCAInfo = tls/missing");
    let id = f.client.commit("refs/heads/main", "c2");
    let own = tls::client_trusting(f.ca.ca_file());
    run_gitperoxide(
        &f.client.path,
        &Remote::Named("origin".into()),
        vec![update(&id)],
        |prepare| prepare.skip_tls_settings(true).with_http_client(own),
        &mut gix::progress::Discard,
    )
    .expect("push");
}

#[test]
fn pushes_identify_the_client() {
    for (config, expected) in [("", false), ("sslCert = tls/client.both", true)] {
        let f = Fixture::new(Kind::ClientCertificates);
        f.configure(&format!("[http]\nsslCAInfo = tls/ca.crt\n{config}"));
        let id = f.client.commit("refs/heads/main", "c2");
        let origin = Remote::Named("origin".into());
        let discard = &mut gix::progress::Discard;
        let result = run_gitperoxide(&f.client.path, &origin, vec![update(&id)], |p| p, discard);
        assert_eq!(result.is_ok(), expected, "{result:?}");
    }
}

/// What the application writes to the snapshot counts, whether gix made a section for variables,
/// to which it is written then, or not.
#[test]
fn settings_written_to_the_snapshot_count_with_any_variable() {
    let good = "[http]\nsslCAInfo = tls/ca.crt";
    let agent = ("GIT_HTTP_USER_AGENT", "x");
    let none = ("GITPEROXIDE_TEST_NOTHING", "");
    let mut fixtures = Fixtures::default();
    for (kind, config, written, variables, expected) in [
        (
            Kind::OtherName,
            "",
            "http.sslVerify=false",
            [none, agent],
            true,
        ),
        (
            Kind::Usual,
            good,
            "http.curloptResolve=h.example:443:127.0.0.1",
            [none, agent],
            false,
        ),
        (
            Kind::Usual,
            "",
            "http.sslCAInfo=tls/ca.crt",
            [none, ("GIT_SSL_CAINFO", "tls/other.crt")],
            true,
        ),
        (
            Kind::OtherName,
            "",
            "gitoxide.http.sslNoVerify=false",
            [("no_proxy", "x"), ("GIT_SSL_NO_VERIFY", "1")],
            false,
        ),
    ] {
        for variable in variables {
            let env = [(WRITTEN, written), variable];
            let f = fixtures.get(kind);
            let success = f.with(config, |f| f.in_process(true, &env));
            assert_eq!(success, expected, "{written} {variable:?}");
        }
    }
}

/// The client would take the settings for the proxy too. No proxy answers here, but only one over
/// https is refused.
#[test]
fn settings_are_refused_with_a_proxy_over_https() {
    let config = "[http]\nsslCAInfo = tls/ca.crt";
    let f = Fixture::new(Kind::Usual);
    for (proxy, expected) in [("https://127.0.0.1:1", true), ("http://127.0.0.1:1", false)] {
        let env = [("https_proxy", proxy)];
        let out = f.with(config, |f| f.output_of_process(true, &env));
        assert!(!out.status.success(), "{proxy}");
        let err = String::from_utf8_lossy(&out.stderr);
        let refused = err.contains("with a proxy over https");
        assert_eq!(refused, expected, "{proxy}: {err}");
        // The other one is followed, and cannot be reached.
        assert_eq!(
            err.contains("tcp connect error"),
            !expected,
            "{proxy}: {err}"
        );
    }
}

/// In a clone and in a bare repository, relative paths start at the current directory.
#[test]
fn relative_paths_start_where_git_is_without_a_worktree() {
    let f = Fixture::new(Kind::Usual);
    let url = f.server.url("srv.git");
    let count = [
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "http.sslCAInfo"),
        ("GIT_CONFIG_VALUE_0", "tls/ca.crt"),
    ];
    for own in [false, true] {
        // The repository is not where the files are.
        let bare = f.dir.path().join(format!("bare{own}.git"));
        Repo::init(&bare, Format::Sha1, true).configure(&format!(
            "[remote \"origin\"]\nurl = {url}\nfetch = +refs/heads/*:refs/remotes/origin/*\n"
        ));
        for clone in [false, true] {
            let mut cmd = if own {
                let mut cmd = Command::new(std::env::current_exe().expect("this program"));
                cmd.args(["--exact", "fetch_in_a_process", "--nocapture"]);
                cmd.env(CHILD, "1");
                cmd
            } else {
                let mut cmd = Command::new("git");
                if cfg!(windows) {
                    cmd.args(["-c", "http.sslBackend=openssl"]);
                }
                match clone {
                    true => cmd.args(["clone", "--quiet", &url, "cloned"]),
                    false => cmd.args(["fetch", "--quiet", "origin"]),
                };
                cmd
            };
            git::isolate(&mut cmd);
            cmd.env_remove("GIT_COMMITTER_DATE").envs(count);
            let dir = f.dir.path().join(format!("{own}{clone}"));
            std::fs::create_dir(&dir).expect("create directory");
            match clone {
                true => cmd.env(CLONE_URL, &url),
                false => cmd.env("GIT_DIR", &bare).env(REPOSITORY, &bare),
            };
            for (from, expected) in [(&dir, false), (&f.client.path, true)] {
                let out = cmd.current_dir(from).output().expect("run the process");
                let text = String::from_utf8_lossy(&out.stderr);
                assert_eq!(out.status.success(), expected, "{own} {clone}: {text}");
            }
            std::fs::remove_dir_all(f.client.path.join("cloned")).ok();
        }
    }
}

#[test]
fn pulls_follow_the_settings() {
    for (config, expected) in [("", false), ("[http]\nsslCAInfo = tls/ca.crt", true)] {
        let run = |own: bool| {
            let f = Fixture::new(Kind::Usual);
            f.configure(config);
            match own {
                true => pull(&f.client.path, Mode::Safe, |prepare| prepare).is_ok(),
                false => git_pull(&f.client.path, Mode::Safe).0,
            }
        };
        assert_eq!((run(false), run(true)), (expected, expected), "{config}");
    }
    let f = Fixture::new(Kind::Usual);
    f.configure("[http]\nsslCAInfo = tls/ca.crt");
    pull(&f.client.path, Mode::Safe, |prepare| {
        prepare.skip_tls_settings(true)
    })
    .expect_err("no CA is trusted");
}

#[test]
fn clones_follow_the_settings() {
    let f = Fixture::new(Kind::Usual);
    let url = f.server.url("srv.git");
    let file = |name: &str| -> String {
        let path: PathBuf = f.client.path.join("tls").join(name);
        path.to_str().expect("UTF-8").replace('\\', "/")
    };
    let (good, missing) = (file("ca.crt"), file("missing"));
    let cases = [(None, false), (Some(&good), true), (Some(&missing), false)];
    for (i, (ca, expected)) in cases.into_iter().enumerate() {
        let mut settings = Vec::new();
        settings.extend(ca.map(|ca| ("http.sslCAInfo", ca.as_str())));
        let mut for_git = settings.clone();
        if cfg!(windows) {
            for_git.push(("http.sslBackend", "openssl"));
        }
        let out = git_clone(f.dir.path(), &for_git, &url, &format!("git{i}"));
        assert_eq!(out.status.success(), expected, "git: {ca:?}");
        let own = f.dir.path().join(format!("own{i}"));
        let result = clone_to(&url, &own, &settings, |prepare| prepare);
        assert_eq!(result.is_ok(), expected, "{ca:?}: {result:?}");
        assert_eq!(own.exists(), expected);
    }
    let skipped = clone_to(
        &url,
        &f.dir.path().join("skipped"),
        &[("http.sslCAInfo", &good)],
        |prepare| prepare.skip_tls_settings(true),
    );
    skipped.expect_err("no CA is trusted");

    // The files are read before connecting, and not again.
    let gone = f.client.path.join("tls/gone.crt");
    std::fs::copy(f.ca.ca_file(), &gone).expect("copy the CA");
    let setting = file("gone.crt");
    f.server.on_fetch(OnFetch::Call(Box::new(move || {
        std::fs::remove_file(&gone).ok();
    })));
    clone_to(
        &url,
        &f.dir.path().join("gone"),
        &[("http.sslCAInfo", &setting)],
        |prepare| prepare,
    )
    .expect("clone");
}

#[test]
fn operations_work_within_a_runtime() {
    let f = Fixture::new(Kind::Usual);
    f.configure("[http]\nsslCAInfo = tls/ca.crt");
    tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a runtime")
        .block_on(async { f.own(|prepare| prepare).map(drop) })
        .expect("fetch");
}

/// Without a crypto provider, the message says what to do.
#[test]
fn a_missing_provider_is_an_error() {
    let f = Fixture::new(Kind::Usual);
    f.configure("[http]\nsslCAInfo = tls/ca.crt");
    let mut cmd = Command::new(std::env::current_exe().expect("this program"));
    git::isolate(&mut cmd);
    let out = cmd
        .args(["--exact", "fetch_in_a_process", "--nocapture"])
        .env(CHILD, "no provider")
        .current_dir(&f.client.path)
        .output()
        .expect("run the process");
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(text.contains("install a crypto provider"), "{text}");
}

/// The many certificates of a system can all be used, in one file or in a directory: a fetch fails
/// only as the remote's is not among them.
#[test]
#[cfg(unix)]
fn certificates_of_the_system_can_be_named() {
    let f = Fixture::new(Kind::Usual);
    for (key, path) in [
        ("sslCAInfo", "/etc/ssl/cert.pem"),
        ("sslCAInfo", "/etc/ssl/certs/ca-certificates.crt"),
        (
            "sslCAInfo",
            "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
        ),
        ("sslCAPath", "/etc/ssl/certs"),
    ] {
        if !Path::new(path).exists() {
            continue;
        }
        let config = format!("[http]\n{key} = {path}");
        let result = f.with(&config, |f| f.own(|prepare| prepare));
        assert!(
            matches!(result, Err(fetch::Error::Handshake(_))),
            "{config}: {result:?}"
        );
    }
}

/// Whether the system's certificates are trusted too, where rustls reads those of a file that a
/// variable names. git does not read it.
#[test]
#[cfg(target_os = "linux")]
fn authorities_of_the_system_are_kept_without_a_file_of_certificates() {
    let f = Fixture::new(Kind::Usual);
    for (config, expected) in [
        ("", true),
        ("[http]\nsslCAInfo = tls/other.crt", false),
        ("[http]\nsslCAPath = tls/others", true),
        ("[http]\nsslCAPath = tls/missing", true),
        (
            "[http]\nsslCAInfo = tls/other.crt\nsslCAPath = tls/others",
            false,
        ),
    ] {
        let system = f.ca.ca_file().to_str().expect("UTF-8").to_owned();
        let env = [("SSL_CERT_FILE", system.as_str())];
        let success = f.with(config, |f| f.in_process(true, &env));
        assert_eq!(success, expected, "{config}");
    }
}

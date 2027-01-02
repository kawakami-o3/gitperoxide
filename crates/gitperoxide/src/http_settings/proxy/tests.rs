use super::*;

/// The URL for the client, or how reading the value fails.
fn read(value: &str) -> String {
    match Server::parse("http.proxy", value.into()) {
        Ok(server) => server.url(),
        Err(Failure::Configure(_)) => "configure".into(),
        Err(Failure::Unsupported(_)) => "unsupported".into(),
    }
}

#[test]
fn proxies_are_read_as_git_and_curl_read_them() {
    for (value, expected) in [
        ("h", "http://h:1080"),
        ("h:3128", "http://h:3128"),
        ("h:", "http://h:1080"),
        ("http://h:80/", "http://h:80"),
        ("https://h", "https://h:443"),
        ("socks://h", "socks4://h:1080"),
        ("socks4://h", "socks4://h:1080"),
        ("socks4a://h:1", "socks4a://h:1"),
        ("socks5://h:1", "socks5://h:1"),
        ("socks5h://[::1]:1", "socks5h://[::1]:1"),
        ("http://[::1]", "http://[::1]:1080"),
        ("u:p@h:1", "http://u:p@h:1"),
        // The first `@` ends the user name and password, so others must be encoded.
        ("http://u:p%40%3a%2F%25x@h:1", "http://u:p%40%3A%2F%25x@h:1"),
        ("http://u:p@q@h:1", "configure"),
        ("http://u:@h:1", "http://u:@h:1"),
        ("socks5://u:p@h:1", "socks5://u:p@h:1"),
        ("HTTP://h:1", "configure"),
        ("ftp://h:1", "configure"),
        ("://h:1", "configure"),
        ("http://", "configure"),
        ("http://:1", "configure"),
        ("http://u:p@", "configure"),
        ("h:0", "configure"),
        ("h:65536", "configure"),
        ("h:+1", "configure"),
        ("h:1x", "configure"),
        ("::1", "configure"),
        ("http://[::1", "configure"),
        ("http://[h]:1", "configure"),
        ("h h:1", "configure"),
        ("h%2Fx:1", "configure"),
        ("1.2.3.999:1", "configure"),
        ("http://h:1/p", "configure"),
        ("http://h:1?q", "configure"),
        ("http://h:1#f", "configure"),
        ("socks5://localhost/p", "unsupported"),
        ("socks4://u@h:1", "unsupported"),
        ("socks://u:p@h:1", "unsupported"),
        ("http://h\u{e9}:1", "unsupported"),
        ("http://u:%ff@h:1", "unsupported"),
        ("http://u:p%0a@h:1", "configure"),
    ] {
        let url = read(value);
        assert_eq!(url, expected, "{value}");
        // gix and the client read what is accepted.
        if url.contains("://") {
            reqwest::Proxy::all(&url).expect("a proxy");
            let parsed: reqwest::Url = url.parse().expect("a URL");
            assert!(parsed.host_str().is_some(), "{value}");
        }
    }
}

#[test]
fn errors_do_not_show_the_value() {
    for value in ["u:secret@h:x", "ftp://u:secret@h", "http://u:secret@h/p"] {
        let failure = Server::parse("http.proxy", value.into()).err();
        let failure = failure.expect("an error");
        assert!(
            !failure.message().contains("secret"),
            "{}",
            failure.message()
        );
    }
}

/// The client would connect without a proxy.
#[test]
fn logins_that_make_the_url_too_long_are_refused() {
    let long = "x".repeat(70_000);
    assert_eq!(read(&format!("u:{long}@h")), "configure");
    let Ok(mut server) = Server::parse("http.proxy", "u@h".into()) else {
        panic!("valid without a password");
    };
    assert!(server.set_login("u".into(), "p".into()).is_ok());
    assert!(server.set_login("u".into(), long).is_err());
}

#[test]
fn helpers_are_asked_about_the_url_as_written() {
    let url = |value: &str| {
        let server = Server::parse("http.proxy", value.into())
            .unwrap_or_else(|failure| panic!("{}", failure.message()));
        assert!(server.needs_password());
        server.credential_url().to_string()
    };
    assert_eq!(url("a%40b@h"), "http://a%40b@h");
    assert_eq!(url("socks5://u@h:1"), "socks5://u@h:1");
    assert_eq!(url("@h"), "http://@h");
}

/// As measured with git and curl 8.14, except where it says so.
#[test]
fn hosts_without_a_proxy_are_those_of_curl() {
    for (host, list, direct) in [
        ("a.b.invalid", "b.invalid", true),
        ("a.b.invalid", ".b.invalid", true),
        ("a.b.invalid", "*.b.invalid", false),
        ("a.b.invalid", "B.INVALID", true),
        ("a.b.invalid", "b.invalid.", true),
        ("a.b.invalid", "x,b.invalid", true),
        ("a.b.invalid", "x,,b.invalid", true),
        ("a.b.invalid", "x b.invalid", false),
        ("a.b.invalid", "x , b.invalid", true),
        ("a.b.invalid", "*", true),
        ("a.b.invalid", "*,x", false),
        ("a.b.invalid", "x,*", false),
        ("a.b.invalid", " * ", false),
        ("a.b.invalid", "a.b.invalid:80", false),
        ("a.b.invalid", "invalid", true),
        ("a.b.invalid", "ab.b.invalid", false),
        ("a.b.invalid", "b.inv", false),
        ("a.b.invalid", "b.invalid;x", false),
        ("a.b.invalid", "http://b.invalid", false),
        ("a.b.invalid", "", false),
        ("a.b.invalid", ".", false),
        ("b.invalid", ".b.invalid", true),
        ("b.invalid", "a.b.invalid", false),
        ("xb.invalid", "b.invalid", false),
        ("a.b.invalid.", "b.invalid", true),
        ("127.9.9.9", "127.9.9.9", true),
        ("127.9.9.9", "127.0.0.0/8", true),
        ("127.9.9.9", "127.0.0.0/33", false),
        ("127.9.9.9", "127.0.0.0/0", false),
        ("127.9.9.9", "127.", false),
        ("127.9.9.9", "9.9", false),
        ("127.9.9.9", "127.9.9.9:1", false),
        ("127.9.9.9", ".9.9.9", false),
        ("127.9.9.9", "127.0.0.0/", false),
        ("127.9.9.9", "127.9.9.9/", true),
        ("127.9.9.9", "127.0.0.0/8x", true),
        ("127.9.9.9", "127.0.0.0/+8", true),
        ("127.9.9.9", "127.0.0.0/-8", false),
        ("127.9.9.9", "127.0.0.0/99999999999", false),
        ("[::1]", "::1", true),
        ("[::1]", "::/0", false),
        // curl does not find these.
        ("[::1]", "[::1]", true),
        ("[::1]", "::1/128", true),
        ("[::1]", "0:0:0:0:0:0:0:1", true),
    ] {
        let list = NoProxy(list.into());
        assert_eq!(list.matches(host), direct, "{host} {list:?}");
        assert_eq!(client_finds(&list, host), direct, "{host} {list:?}");
    }
}

/// Whether gix connects to `host` without a proxy (`bypasses_proxy()` in gix-transport).
fn client_finds(list: &NoProxy, host: &str) -> bool {
    let list = list.for_client();
    let uri = format!("http://{host}").parse().expect("a URI");
    list == "*"
        || hyper_util::client::proxy::matcher::Matcher::builder()
            .all("http://proxy.invalid")
            .no(list)
            .build()
            .intercept(&uri)
            .is_none()
}

#[test]
fn the_client_finds_the_same_hosts_without_a_proxy() {
    const HOSTS: &[&str] = &[
        "a",
        "b.a",
        "c.b.a",
        "xa",
        "a.",
        "b.a.",
        "1.2.3.4",
        "1.2.3.5",
        "1.2.200.1",
        "[::1]",
        "[1:2::3]",
        "[::ffff:1.2.3.4]",
    ];
    const PARTS: &[&str] = &[
        "a",
        "b.a",
        "A",
        "x",
        "1.2.3.4",
        "1.2",
        "::1",
        "[::1]",
        "1:2::",
        "[1:2::3]",
        "1:2:0::3",
        "::ffff:1.2.3.4",
        ".",
        "*",
        ",",
        ",",
        ",",
        " ",
        "\t",
        "/",
        "/0",
        "/8",
        "/24",
        "/32",
        "/33",
        "/128",
        "/129",
        "/+8",
        "/-1",
        "/8x",
        "/08",
        ":80",
        "http://",
        ";",
        "\u{e9}",
    ];
    let mut state = 1_u64;
    let mut random = |below: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (state >> 33) as usize % below
    };
    let mut direct = 0;
    for _ in 0..200_000 {
        let count = 1 + random(7);
        let list: String = (0..count).map(|_| PARTS[random(PARTS.len())]).collect();
        let list = NoProxy(list.into());
        let host = HOSTS[random(HOSTS.len())];
        let expected = list.matches(host);
        assert_eq!(client_finds(&list, host), expected, "{host} {list:?}");
        direct += usize::from(expected);
    }
    assert!(direct > 5_000, "{direct}");
}

/// The way from `url` with the settings `text`, overrides and variables: `-` for a direct one,
/// `>` before a proxy only for redirects, and `!` if redirects are not followed.
fn choose(url: &str, text: &str, overrides: &str, variables: &[(&str, &str)]) -> String {
    use gix::config::{File, Source, file::Metadata};
    let parse = |text: &str, source| {
        let meta = Metadata::from(source);
        File::from_bytes_no_includes(text.as_bytes(), meta, Default::default())
            .expect("valid configuration")
    };
    let mut config = parse(text, Source::Local);
    config
        .append(parse(overrides, Source::Api))
        .expect("appended");
    // As gix does it.
    for (section, key, names) in super::super::VARIABLES {
        for name in *names {
            if let Some((_, value)) = variables.iter().find(|(other, _)| other == name) {
                let (section, subsection) = section;
                let subsection = subsection.map_or(String::new(), |name| format!(" \"{name}\""));
                let text = format!("[{section}{subsection}]\n{key} = \"{value}\"\n");
                config
                    .append(parse(&text, Source::EnvOverride))
                    .expect("appended");
            }
        }
    }
    let var = |name: &str| {
        let found = variables.iter().find(|(other, _)| *other == name);
        found.map(|(_, value)| value.into())
    };
    let remotes = remote_config::Remotes::from_config(&config, gix::hash::Kind::Sha1);
    let remotes = remotes.expect("valid remotes");
    let mut collected = Collected::default();
    for section in config.sections() {
        let header = section.header();
        if header.name() == "http" && section.meta().source != Source::EnvOverride {
            for entry in crate::git_config::entries(&section).expect("valid entries") {
                collected.set(
                    &entry.key,
                    entry.value.as_ref().map(|value| value.as_bstr()),
                );
            }
        }
    }
    let url = gix::url::parse(url).expect("valid URL");
    let (settings, reason) =
        match collected.choose(&config, &url, remotes.find("origin".into()), &var) {
            Ok(found) => found,
            Err(Failure::Configure(_)) => return "configure".into(),
            Err(Failure::Unsupported(_)) => return "unsupported".into(),
        };
    let way = match &settings.way {
        Way::Direct => "-".to_owned(),
        Way::Proxy(server) => server.url(),
        Way::Redirected(server) => format!(">{}", server.url()),
    };
    let no_proxy = match settings.no_proxy.0.as_slice() {
        b"" => String::new(),
        list => format!(" {}", list.as_bstr()),
    };
    format!(
        "{way}{no_proxy}{}",
        if reason.is_some() { " !" } else { "" }
    )
}

#[test]
fn proxies_are_chosen_as_git_chooses_them() {
    const S: &str = "https://r.example/r.git";
    const P: &str = "http://r.example/r.git";
    let http = "[http]\nproxy = s:1\n";
    let remote = "[remote \"origin\"]\nproxy = r:1\n";
    let both = &format!("{http}{remote}");
    let all: &[_] = &[
        ("https_proxy", "v:1"),
        ("http_proxy", "p:1"),
        ("all_proxy", "a:1"),
    ];
    type Case<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)], &'a str);
    let cases: &[Case<'_>] = &[
        (S, "", &[], "-"),
        (S, both, all, "http://r:1"),
        (S, http, all, "http://s:1"),
        (S, "", all, "http://v:1"),
        (P, "", all, "http://p:1"),
        (S, "", &[("http_proxy", "p:1")], "-"),
        (S, "", &[("all_proxy", "a:1")], "http://a:1"),
        (S, "", &[("ALL_PROXY", "a:1")], "http://a:1"),
        (S, "", &[("HTTPS_PROXY", "V:1")], "http://V:1"),
        (
            S,
            "",
            &[("HTTPS_PROXY", "V:1"), ("https_proxy", "v:1")],
            "http://v:1",
        ),
        // An empty value is one.
        (S, "[http]\nproxy =\n", all, "-"),
        (
            S,
            &format!("{http}[remote \"origin\"]\nproxy =\n"),
            all,
            "-",
        ),
        (S, "", &[("HTTPS_PROXY", "V:1"), ("https_proxy", "")], "-"),
        (S, "", &[("https_proxy", ""), ("all_proxy", "a:1")], "-"),
        (
            S,
            http,
            &[("NO_PROXY", "x"), ("no_proxy", "y")],
            "http://s:1 y",
        ),
        (
            S,
            http,
            &[("NO_PROXY", "x"), ("no_proxy", "")],
            "http://s:1",
        ),
        // curl reads the variables for where a redirect leads, and takes an empty one for none.
        (P, "", &[("https_proxy", "v:1")], ">http://v:1"),
        (
            P,
            "",
            &[("HTTPS_PROXY", "V:1"), ("https_proxy", "")],
            ">http://V:1",
        ),
        (
            P,
            "",
            &[("https_proxy", "v:1"), ("NO_PROXY", "x"), ("no_proxy", "")],
            ">http://v:1 x",
        ),
        (P, "", &[("https_proxy", "v:1"), ("http_proxy", "")], "-"),
        (P, "", &[("https_proxy", "ftp://v:1")], "- !"),
        (P, "", &[("https_proxy", "u@v:1")], "- !"),
        (P, "", &[("https_proxy", "u:p@v:1")], ">http://u:p@v:1"),
        (S, "", &[("https_proxy", "ftp://v:1")], "configure"),
    ];
    for (url, text, variables, expected) in cases {
        assert_eq!(
            choose(url, text, "", variables),
            *expected,
            "{url} {text} {variables:?}"
        );
    }
    // What the caller gives takes the place of variables, but not of settings.
    for (text, overrides, expected) in [
        ("", "[gitoxide \"https\"]\nproxy = c:1\n", "http://c:1"),
        ("", "[gitoxide \"https\"]\nproxy =\n", "-"),
        ("", "[gitoxide \"https\"]\nproxy\n", "configure"),
        (http, "[gitoxide \"https\"]\nproxy = c:1\n", "http://s:1 n"),
        (both, "[remote \"origin\"]\nproxy = c:1\n", "http://c:1 n"),
        (http, "[gitoxide \"http\"]\nnoProxy =\n", "http://s:1"),
    ] {
        let variables = [("https_proxy", "v:1"), ("no_proxy", "n")];
        let found = choose(S, text, overrides, &variables);
        let found = found.trim_end_matches(if expected.ends_with(" n") { "" } else { " n" });
        assert_eq!(found, expected, "{text} {overrides}");
    }
    // git does not know the setting of gix.
    assert_eq!(
        choose(S, "[gitoxide \"https\"]\nproxy = c:1\n", "", &[]),
        "-"
    );
}

#[test]
fn methods_other_than_basic_are_refused_where_a_user_name_would_be_sent() {
    const S: &str = "https://r.example/r.git";
    let variable = "GIT_HTTP_PROXY_AUTHMETHOD";
    for (proxy, method, env, works) in [
        ("u:p@s:1", "", None, true),
        ("u:p@s:1", "[http]\nproxyAuthMethod = basic", None, true),
        ("u:p@s:1", "[http]\nproxyAuthMethod = anyauth", None, true),
        // git warns about it and takes any.
        ("u:p@s:1", "[http]\nproxyAuthMethod = NTLM", None, true),
        ("u:p@s:1", "[http]\nproxyAuthMethod = ntlm", None, false),
        ("u@s:1", "[http]\nproxyAuthMethod = digest", None, false),
        ("s:1", "[http]\nproxyAuthMethod = negotiate", None, true),
        (
            "socks5://u:p@s:1",
            "[http]\nproxyAuthMethod = digest",
            None,
            true,
        ),
        (
            "u:p@s:1",
            "[http]\nproxyAuthMethod = digest\n[remote \"origin\"]\nproxyAuthMethod = basic",
            None,
            true,
        ),
        (
            "u:p@s:1",
            "[remote \"origin\"]\nproxyAuthMethod = digest",
            Some("basic"),
            true,
        ),
        (
            "u:p@s:1",
            "[remote \"origin\"]\nproxyAuthMethod = digest",
            Some(""),
            true,
        ),
        ("u:p@s:1", "", Some("digest"), false),
    ] {
        let text = format!("[http]\nproxy = {proxy}\n{method}\n");
        let variables: Vec<_> = env.map(|value| (variable, value)).into_iter().collect();
        let found = choose(S, &text, "", &variables);
        assert_eq!(found != "unsupported", works, "{text} {env:?}: {found}");
    }
}

#[test]
fn proxies_over_tls_have_no_settings_of_their_own() {
    for (url, text, variables, expected) in [
        (
            "https://r.example/r",
            "proxy = https://s:1",
            &[][..],
            "https://s:1",
        ),
        (
            "https://r.example/r",
            "proxy = https://s:1\nproxySSLCAInfo = x",
            &[],
            "unsupported",
        ),
        (
            "http://r.example/r",
            "proxy = https://s:1\nproxySSLCert = x",
            &[],
            "unsupported",
        ),
        (
            "https://r.example/r",
            "proxy = s:1\nproxySSLCAInfo = x",
            &[],
            "http://s:1",
        ),
        // Without a certificate, git does not use it.
        (
            "https://r.example/r",
            "proxy = https://s:1\nproxySSLKey = x",
            &[],
            "https://s:1",
        ),
        (
            "https://r.example/r",
            "proxy = https://s:1\nproxySSLCAInfo = x",
            &[("no_proxy", "r.example")],
            "https://s:1 r.example !",
        ),
        // The client connects to 127.0.0.1, which is not in the list.
        (
            "https://127.1/r",
            "proxy = https://s:1\nproxySSLCAInfo = x",
            &[("no_proxy", "127.1")],
            "unsupported",
        ),
        (
            "https://r.example/r",
            "proxy = https://s:1",
            &[("GIT_PROXY_SSL_CAINFO", "x")],
            "unsupported",
        ),
        (
            "http://r.example/r",
            "",
            &[("https_proxy", "https://v:1"), ("GIT_PROXY_SSL_CERT", "x")],
            ">https://v:1 !",
        ),
    ] {
        let found = choose(url, &format!("[http]\n{text}\n"), "", variables);
        assert_eq!(found, expected, "{url} {text} {variables:?}");
    }
}

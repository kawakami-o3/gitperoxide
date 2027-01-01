use std::collections::HashMap;

use super::tls::{Backend, certificates, check};
use super::*;

const CERTIFICATE: &str = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
const KEY: &str = "-----BEGIN PRIVATE KEY-----\nBBBB\n-----END PRIVATE KEY-----\n";

/// A directory of files, which is removed when dropped.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str, files: &[(&str, &str)]) -> Dir {
        let path = std::env::temp_dir().join(format!(
            "gitperoxide-http-settings-{}-{name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create directory");
        for (name, content) in files {
            let file = path.join(name);
            std::fs::create_dir_all(file.parent().expect("a parent")).expect("create directory");
            std::fs::write(file, content).expect("write file");
        }
        Dir(path)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

fn config(text: &str) -> gix::config::File {
    gix::config::File::try_from(text).expect("valid configuration")
}

/// Add `text` to `config`, as read from `source`.
fn with(mut config: gix::config::File, text: &str, source: Source) -> gix::config::File {
    let more = gix::config::File::from_bytes_no_includes(
        text.as_bytes(),
        gix::config::file::Metadata::from(source),
        Default::default(),
    )
    .expect("valid configuration");
    config.append(more).expect("appended");
    config
}

/// What the settings give, with files below `base`.
fn material_with(
    config: &gix::config::File,
    variables: &[(&str, &str)],
    base: &Path,
    windows: bool,
) -> Result<Material, Failure> {
    let mut collected = Collected::default();
    let url = crate::url_match::normalize("https://h.example/r.git/".into(), false);
    crate::url_match::scan(
        config,
        "http",
        url.as_ref(),
        crate::url_match::Select::MostSpecific,
        None,
        &mut |key, value| collected.set(key, value, Some(base)),
    )
    .map_err(Failure::Configure)?;
    let variables: HashMap<&str, &str> = variables.iter().copied().collect();
    collected
        .overlay(config, &|name| variables.get(name).map(OsString::from))
        .map_err(Failure::Configure)?;
    collected.material(Some(base), windows)
}

fn show(result: Result<Material, Failure>) -> String {
    match result {
        Err(Failure::Unsupported(_)) => "unsupported".into(),
        Err(Failure::Configure(_)) => "configure".into(),
        Ok(material) => {
            let mut text = material.settings.join(" ");
            if !material.authorities.is_empty() {
                let only = if material.only_authorities {
                    "only"
                } else {
                    "also"
                };
                text.push_str(&format!(" {only} {}", material.authorities.len()));
            }
            text
        }
    }
}

fn files(name: &str) -> Dir {
    let encrypted =
        "-----BEGIN ENCRYPTED PRIVATE KEY-----\nCC\n-----END ENCRYPTED PRIVATE KEY-----";
    let old = "-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\n\nCC\n\
               -----END RSA PRIVATE KEY-----";
    Dir::new(
        name,
        &[
            ("ca.crt", &CERTIFICATE.repeat(2)),
            ("text", "no certificate"),
            ("cert", CERTIFICATE),
            ("both", &format!("{KEY}{CERTIFICATE}")),
            ("key", KEY),
            ("encrypted", encrypted),
            ("old", old),
            ("dir/0123abcd.0", CERTIFICATE),
            ("dir/0123abcd.1", CERTIFICATE),
            ("dir/0123abcd.r0", CERTIFICATE),
            ("dir/FEDCBA98.0", CERTIFICATE),
            // Not found, as OpenSSL counts from 0 without leading zeros.
            ("dir/89abcdef.1", CERTIFICATE),
            ("dir/01234567.00", CERTIFICATE),
            ("dir/ca.pem", CERTIFICATE),
            ("none/ca.pem", CERTIFICATE),
        ],
    )
}

#[test]
fn settings_are_followed_as_git_follows_them() {
    let dir = files("followed");
    for (text, expected) in [
        ("", ""),
        ("sslVerify", ""),
        ("sslVerify = false", "http.sslVerify"),
        // Files of certificates are not read then.
        ("sslVerify = false\nsslCAInfo = missing", "http.sslVerify"),
        ("sslCAInfo = ca.crt", "http.sslCAInfo only 2"),
        ("sslCAInfo = missing", "configure"),
        ("sslCAInfo = text", "configure"),
        ("sslCAInfo = ", "configure"),
        ("sslCAInfo = \":(optional)ca.crt\"", "http.sslCAInfo only 2"),
        // An optional file that is missing takes back the value before it.
        ("sslCAInfo = ca.crt\nsslCAInfo = :(optional)missing", ""),
        ("sslCAInfo = %(prefix)/ca.crt", "unsupported"),
        (
            "sslVerify = false\nsslCAInfo = %(prefix)/c",
            "http.sslVerify",
        ),
        ("sslCAPath = dir", "http.sslCAPath also 2"),
        ("sslCAPath = none", ""),
        ("sslCAPath = missing", ""),
        ("sslCAPath = ", "configure"),
        ("sslCAInfo = ca.crt\nsslCAPath = ", "configure"),
        (
            "sslCAInfo = ca.crt\nsslCAPath = dir",
            "http.sslCAInfo http.sslCAPath only 4",
        ),
        // Without certificates in the directory, those of the system do not come back.
        (
            "sslCAInfo = ca.crt\nsslCAPath = none",
            "http.sslCAInfo only 2",
        ),
        ("sslCert = both", "http.sslCert"),
        ("sslCert = cert\nsslKey = key", "http.sslCert"),
        ("sslCert = cert", "configure"),
        ("sslCert = key", "configure"),
        ("sslCert = missing", "configure"),
        ("sslCert = ", "configure"),
        ("sslCert = both\nsslKey = ", "configure"),
        ("sslKey = missing", ""),
        ("sslCert = cert\nsslKey = encrypted", "unsupported"),
        ("sslCert = cert\nsslKey = old", "unsupported"),
        ("sslCert = both\nsslCertPasswordProtected", "unsupported"),
        ("sslCertPasswordProtected", ""),
        (
            "sslCert = both\nsslCertType = pem\nsslKeyType = ",
            "http.sslCert",
        ),
        ("sslCert = both\nsslCertType = DER", "unsupported"),
        ("sslCert = both\nsslKeyType = ENG", "unsupported"),
        ("sslCertType = DER", ""),
        ("sslVersion = tlsv1.3", "http.sslVersion"),
        ("sslVersion = tlsv1.2", ""),
        ("sslVersion = sslv3", ""),
        ("sslVersion = unknown", ""),
        ("pinnedPubkey = sha256//AAAA", "unsupported"),
        ("sslVerify = false\npinnedPubkey = key", "unsupported"),
    ] {
        let config = config(&format!("[http]\n{text}\n"));
        assert_eq!(
            show(material_with(&config, &[], &dir.0, false)),
            expected,
            "{text}"
        );
    }
}

/// Only a missing file is one that an optional path may name.
#[test]
#[cfg(unix)]
fn optional_paths_that_cannot_be_read_fail() {
    let dir = files("optional");
    let config = config("[http]\nsslCAInfo = ca.crt\nsslCAInfo = :(optional)text/x\n");
    let result = material_with(&config, &[], &dir.0, false);
    assert_eq!(show(result), "configure");
}

#[test]
fn variables_count_more_than_settings() {
    let dir = files("variables");
    let url = "[http \"https://h.example\"]\nsslCAInfo = missing\nsslVersion = tlsv1.3\n\
               sslCert = missing\n";
    let run = |text: &str, made_from_variables: &str, variables: &[(&str, &str)]| {
        let config = with(config(text), made_from_variables, Source::EnvOverride);
        show(material_with(&config, variables, &dir.0, false))
    };
    let both: &[_] = &[
        ("GIT_SSL_CERT", "both"),
        ("GIT_SSL_CAINFO", "ca.crt"),
        ("GIT_SSL_VERSION", ""),
    ];
    assert_eq!(
        run(url, "[http]\nsslCAInfo = ca.crt\nsslVersion = ", both),
        "http.sslCAInfo http.sslCert only 2"
    );
    for (variables, expected) in [
        (&[("GIT_SSL_CERT", "")][..], "configure"),
        (
            &[("GIT_SSL_CERT", "cert"), ("GIT_SSL_KEY", "key")],
            "http.sslCert",
        ),
        (
            &[("GIT_SSL_CERT", "both"), ("GIT_SSL_CERT_TYPE", "DER")],
            "unsupported",
        ),
        (
            &[("GIT_SSL_CERT", "both"), ("GIT_SSL_KEY_TYPE", "DER")],
            "unsupported",
        ),
        // Its value does not matter.
        (
            &[
                ("GIT_SSL_CERT", "both"),
                ("GIT_SSL_CERT_PASSWORD_PROTECTED", "false"),
            ],
            "unsupported",
        ),
        (&[("GIT_SSL_CAPATH", "dir")], "http.sslCAPath also 2"),
        // Not expanded: a directory of this name does not exist.
        (&[("GIT_SSL_CAPATH", ":(optional)dir")], ""),
    ] {
        assert_eq!(run("", "", variables), expected, "{variables:?}");
    }
    // Not expanded either.
    let optional = [("GIT_SSL_CAINFO", ":(optional)ca.crt")];
    assert_eq!(
        run("", "[http]\nsslCAInfo = :(optional)ca.crt", &optional),
        "configure"
    );
    // What a caller wrote to the section of the variables is configuration.
    let other = [("GIT_SSL_CAINFO", "missing")];
    assert_eq!(
        run("", "[http]\nsslCAInfo = ca.crt", &other),
        "http.sslCAInfo only 2"
    );
    // What `GIT_CONFIG_COUNT` sets is configuration.
    let config = with(config(url), "[http]\nsslCAInfo = ca.crt", Source::Env);
    assert_eq!(
        show(material_with(&config, &[], &dir.0, false)),
        "configure"
    );
}

#[test]
fn verification_is_turned_off_by_the_variable_but_not_by_files() {
    let setting = |value: &str| format!("[gitoxide \"http\"]\nsslNoVerify{value}\n");
    let run = |sections: &[(&str, Source)], variable: Option<&str>| {
        let mut all = config("");
        for (value, source) in sections {
            all = with(all, &setting(value), *source);
        }
        let variables: Vec<_> = variable
            .map(|v| ("GIT_SSL_NO_VERIFY", v))
            .into_iter()
            .collect();
        show(material_with(&all, &variables, Path::new("."), false))
    };
    let off = "http.sslVerify";
    for value in ["", "false", "true"] {
        let text = format!(" = {value}");
        assert_eq!(
            run(&[(&text, Source::EnvOverride)], Some(value)),
            off,
            "{value}"
        );
        assert_eq!(run(&[(&text, Source::Local)], None), "", "{value}");
    }
    // An override is a boolean, and counts more than the variable, which gix puts after it. So does
    // what a caller wrote to the section of the variables, whether this one is set or not.
    let variable = (" = 1", Source::EnvOverride);
    for source in [Source::Api, Source::Cli, Source::EnvOverride] {
        assert_eq!(run(&[(" = true", source)], None), off);
        assert_eq!(run(&[(" = false", source)], None), "");
        assert_eq!(run(&[(" = false", source)], Some("1")), "");
        assert_eq!(run(&[(" = maybe", source)], None), "configure");
    }
    for source in [Source::Api, Source::Cli] {
        assert_eq!(run(&[(" = false", source), variable], Some("1")), "");
    }
    let both = [(" = true", Source::Cli), (" = false", Source::Api)];
    assert_eq!(run(&both, None), "");
}

#[test]
fn proxies_over_https_are_refused_with_settings() {
    let material = Material {
        settings: vec!["http.sslVerify"],
        ..Default::default()
    };
    for (name, value, allowed) in [
        ("https_proxy", "https://u:secret@h", false),
        ("ALL_PROXY", "HTTPS://h", false),
        ("http_proxy", "http://h", true),
        ("https_proxy", "h:1", true),
        ("https_proxy", "", true),
    ] {
        let result = check_proxies(&material, &|other| (other == name).then(|| value.into()));
        assert_eq!(result.is_ok(), allowed, "{name} {value}");
        if let Err(err) = result {
            assert!(err.message().contains(name) && !err.message().contains("secret"));
        }
    }
}

#[test]
fn schannel_has_its_own_certificates_unless_told_otherwise() {
    let dir = files("schannel");
    for (text, windows, expected) in [
        ("sslCAInfo = ca.crt\nsslCAPath = dir", true, ""),
        (
            "sslCAInfo = ca.crt\nschannelUseSSLCAInfo",
            true,
            "http.sslCAInfo only 2",
        ),
        ("sslCAInfo = missing", true, ""),
        ("sslCert = both", true, "unsupported"),
    ] {
        let config = config(&format!("[http]\nsslBackend = schannel\n{text}\n"));
        assert_eq!(
            show(material_with(&config, &[], &dir.0, windows)),
            expected,
            "{text}"
        );
    }
    let mut collected = Collected::default();
    collected
        .set("sslbackend", Some("schannel".into()), None)
        .expect("set");
    assert!(collected.check_backend(false).is_err());
    assert!(collected.check_backend(true).is_ok());
    collected
        .set("sslbackend", Some("openssl".into()), None)
        .expect("set");
    assert!(collected.check_backend(false).is_ok());
}

#[test]
fn implementations_refuse_what_they_cannot_do() {
    let material = |edit: &dyn Fn(&mut Material)| {
        let mut material = Material {
            settings: vec!["http.sslCAInfo"],
            ..Default::default()
        };
        edit(&mut material);
        material
    };
    let plain = material(&|_| {});
    let tls13 = material(&|m| m.tls13_only = true);
    let pkcs8 = material(&|m| m.identity = Some((Vec::new(), Key::Pkcs8(Vec::new()))));
    let other = material(&|m| m.identity = Some((Vec::new(), Key::Other(Vec::new()))));
    let works = |material: &Material, backend, macos| check(material, backend, macos).is_ok();
    for material in [&plain, &tls13, &pkcs8, &other] {
        assert!(!works(material, None, false));
        assert!(works(material, Some(Backend::Rustls), true));
    }
    let native = Some(Backend::Native);
    assert!(works(&plain, native, true) && works(&pkcs8, native, true));
    assert!(works(&tls13, native, false) && !works(&tls13, native, true));
    assert!(!works(&other, native, false));
}

#[test]
fn blocks_of_pem_are_found_among_other_text() {
    let windows = CERTIFICATE.replace('\n', "\r\n");
    let old = CERTIFICATE.replace("CERTIFICATE", "X509 CERTIFICATE");
    let text = format!("# comment\r\n{windows}junk\n{KEY}{old}");
    let found = certificates(text.as_bytes()).expect("nothing is cut off");
    assert_eq!(found, [CERTIFICATE.as_bytes(); 2]);
    for end in [
        "-----BEGIN CERTIFICATE-----\nAAAA",
        "-----BEGIN CERTIFICATE-----\nAAAA\n",
    ] {
        assert!(certificates(format!("{text}{end}").as_bytes()).is_none());
        assert!(certificates(format!("{end}\n{text}").as_bytes()).is_none());
    }
    assert!(Key::find(text.as_bytes()) == Some(Key::Pkcs8(KEY.into())));
    assert!(Key::find(CERTIFICATE.as_bytes()).is_none());
    // OpenSSL writes the parameters of a curve before the key.
    let sec1 = "-----BEGIN EC PRIVATE KEY-----\nAA\n-----END EC PRIVATE KEY-----\n";
    let text = format!("-----BEGIN EC PARAMETERS-----\nAA\n-----END EC PARAMETERS-----\n{sec1}");
    assert!(Key::find(text.as_bytes()) == Some(Key::Other(sec1.into())));
}

/// `config_snapshot_mut()` writes to the section of the variables, and to others of that source.
#[test]
fn only_the_sections_of_variables_have_their_values() {
    let var = |name: &str| (name == "https_proxy").then(|| "v:1".into());
    let value = BString::from("v:1");
    for (source, section, value, expected) in [
        (Source::EnvOverride, GIX_HTTPS, &value, true),
        (Source::EnvOverride, GIX_HTTPS, &"w:1".into(), false),
        (Source::EnvOverride, ("http", None), &value, false),
        (
            Source::EnvOverride,
            ("http", Some("https://h.example")),
            &value,
            false,
        ),
        (Source::Api, GIX_HTTPS, &value, false),
    ] {
        let meta = gix::config::file::Metadata::from(source);
        let found = is_variable(&meta, section, "proxy", Some(value), &var);
        assert_eq!(found, expected, "{source:?} {section:?} {value}");
    }
}

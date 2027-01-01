//! The settings of git that say how the HTTP client verifies the remote and identifies itself:
//! `http.ssl*`, `http.pinnedPubkey` and the environment variables that take their place. Those of
//! proxies are in [`proxy`].
//!
//! [`Collected`] takes the values as they are chosen by URL. [`Collected::material()`] lays the
//! environment over them and reads the files, as git's `http_init` and `get_curl_handle` do, and
//! [`tls`] gives the result to the client.

pub(crate) mod proxy;
pub(crate) mod tls;

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use gix::bstr::{BStr, BString, ByteSlice};
use gix::config::Source;

use crate::git_config;
use crate::remote_config::Remote;
use tls::{Key, Material};

/// What the operation says about how the settings apply.
pub(crate) struct Context<'a> {
    /// Where relative paths start: the top of the worktree, to which git changes before it reads
    /// files. `None` for the current directory, where git is without a worktree and in a clone.
    pub(crate) base: Option<&'a Path>,
    /// Neither follow nor refuse the settings of TLS.
    pub(crate) skip_tls: bool,
    /// Neither follow nor refuse the settings of proxies, and leave those of the client alone.
    pub(crate) skip_proxy: bool,
    /// The remote that has the given name, which may be a URL as it was given.
    pub(crate) remote: Option<&'a Remote>,
}

/// Why settings cannot be followed. The message names the setting and a path, never the content
/// of a file.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    /// git follows them.
    Unsupported(String),
    /// git fails too.
    Configure(String),
}

impl Failure {
    pub(crate) fn message(&self) -> &str {
        match self {
            Failure::Unsupported(message) | Failure::Configure(message) => message,
        }
    }
}

/// A file or directory that a setting names.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Location {
    /// The path as git expands it. An empty one is set, and names nothing.
    Path(PathBuf),
    /// Below `%(prefix)/`, where git is installed, which is not known.
    BelowPrefix,
}

/// The values of `http.*` about TLS that apply to a URL.
#[derive(Debug, Default)]
pub(crate) struct Collected {
    verify: Option<bool>,
    ca_info: Option<Location>,
    ca_path: Option<Location>,
    cert: Option<Location>,
    cert_type: Option<BString>,
    key: Option<Location>,
    key_type: Option<BString>,
    password_protected: bool,
    version: Option<BString>,
    backend: Option<BString>,
    schannel_uses_ca_info: bool,
    pinned_key: bool,
}

impl Collected {
    /// Take the value of `http.<key>`, after the values on which git fails as it reads them were
    /// refused.
    pub(crate) fn set(
        &mut self,
        key: &str,
        value: Option<&BStr>,
        base: Option<&Path>,
    ) -> Result<(), String> {
        let boolean = || git_config::git_bool(value).unwrap_or_default();
        let text = || value.map(ToOwned::to_owned);
        let path = || match value {
            Some(value) => locate(key, value, base),
            None => Ok(None),
        };
        match key {
            "sslverify" => self.verify = Some(boolean()),
            "sslcainfo" => self.ca_info = path()?,
            "sslcapath" => self.ca_path = path()?,
            "sslcert" => self.cert = path()?,
            "sslcerttype" => self.cert_type = text(),
            "sslkey" => self.key = path()?,
            "sslkeytype" => self.key_type = text(),
            "sslcertpasswordprotected" => self.password_protected = boolean(),
            "sslversion" => self.version = text(),
            "sslbackend" => self.backend = text(),
            "schannelusesslcainfo" => self.schannel_uses_ca_info = boolean(),
            "pinnedpubkey" => self.pinned_key = path()?.is_some(),
            _ => {}
        }
        Ok(())
    }

    /// Lay the environment over the values, as git does once it has read the configuration:
    /// a variable counts more than any setting, also one of `http.<url>`. Those that gix reads are
    /// in `config`; `var` reads the others.
    ///
    /// The values of variables are not expanded.
    pub(crate) fn overlay(
        &mut self,
        config: &gix::config::File,
        var: &dyn Fn(&str) -> Option<OsString>,
    ) -> Result<(), String> {
        let location = |value: BString| {
            gix::path::from_bstring(value)
                .map(Location::Path)
                .map_err(|_| "a path in the environment that is not UTF-8".to_owned())
        };
        let from_variable = |key| -> Result<Option<Value>, String> {
            let all = values(config, HTTP, key, Source::EnvOverride, var)?;
            let mut variables = all.into_iter().filter(|(_, variable)| *variable);
            Ok(variables.next_back().map(|(value, _)| value))
        };
        if let Some(value) = from_variable("sslcainfo")? {
            self.ca_info = Some(location(value.unwrap_or_default())?);
        }
        if let Some(value) = from_variable("sslversion")? {
            self.version = value;
        }
        for (name, value) in [
            ("GIT_SSL_CAPATH", &mut self.ca_path),
            ("GIT_SSL_CERT", &mut self.cert),
            ("GIT_SSL_KEY", &mut self.key),
        ] {
            if let Some(path) = var(name) {
                *value = Some(Location::Path(path.into()));
            }
        }
        for (name, value) in [
            ("GIT_SSL_CERT_TYPE", &mut self.cert_type),
            ("GIT_SSL_KEY_TYPE", &mut self.key_type),
        ] {
            if let Some(text) = var(name) {
                *value = Some(text.to_string_lossy().into_owned().into());
            }
        }
        if var("GIT_SSL_CERT_PASSWORD_PROTECTED").is_some() {
            self.password_protected = true;
        }
        if no_verify(config, var)? {
            self.verify = Some(false);
        }
        Ok(())
    }

    /// Read the files that the settings name, and find what the client needs. Empty if the
    /// settings leave it as it is.
    pub(crate) fn material(self, base: Option<&Path>, windows: bool) -> Result<Material, Failure> {
        let schannel = windows
            && (self.backend.as_ref())
                .is_some_and(|backend| backend.eq_ignore_ascii_case(b"schannel"));
        if self.pinned_key {
            return Err(Failure::Unsupported(
                "http.pinnedPubkey, which the HTTP client cannot check".into(),
            ));
        }
        let mut material = Material::default();
        if self.verify == Some(false) {
            material.accept_any_certificate = true;
            material.settings.push("http.sslVerify");
        } else {
            self.authorities(&mut material, base, schannel)?;
        }
        if schannel && self.cert.is_some() {
            return Err(Failure::Unsupported(
                "http.sslCert with http.sslBackend=schannel, where it names a certificate in a \
                 store of Windows"
                    .into(),
            ));
        }
        self.identity(&mut material, base)?;
        // The oldest version that reqwest's TLS implementations speak is 1.2, so that an older one
        // or 1.2 itself changes nothing. git warns about a name it does not know and goes on.
        if self.version.is_some_and(|version| version == "tlsv1.3") {
            material.tls13_only = true;
            material.settings.push("http.sslVersion");
        }
        Ok(material)
    }

    /// The certificates to trust.
    ///
    /// With `http.sslCAInfo`, these are all. `http.sslCAPath` alone adds to those of the system.
    /// That is how git works with a curl that has a default file, but no default directory, as on
    /// macOS, Fedora and Arch. The one of Debian and Alpine has both, where `http.sslCAInfo` alone
    /// adds to those of the system.
    fn authorities(
        &self,
        material: &mut Material,
        base: Option<&Path>,
        schannel: bool,
    ) -> Result<(), Failure> {
        // curl has no directory of certificates with schannel, and git does not give it the file
        // unless asked to.
        let info = self
            .ca_info
            .as_ref()
            // git compares the name as it is, unlike curl, which chooses the implementation.
            .filter(|_| {
                !schannel
                    || self.schannel_uses_ca_info
                    || self.backend.as_ref().is_some_and(|name| name != "schannel")
            });
        let path = self.ca_path.as_ref().filter(|_| !schannel);
        if let Some(info) = info {
            let (path, content) = read("http.sslCAInfo", info, base)?;
            let found = certificates("http.sslCAInfo", &path, &content)?;
            material.authorities = found;
            material.only_authorities = true;
            material.settings.push("http.sslCAInfo");
        }
        if let Some(path) = path {
            let found = hashed("http.sslCAPath", path, base)?;
            if !found.is_empty() {
                material.authorities.extend(found);
                material.settings.push("http.sslCAPath");
            }
        }
        Ok(())
    }

    /// The client certificate. A key without one is not used, as with curl.
    fn identity(&self, material: &mut Material, base: Option<&Path>) -> Result<(), Failure> {
        let Some(cert) = &self.cert else {
            return Ok(());
        };
        for (setting, value) in [
            ("http.sslCertType", &self.cert_type),
            ("http.sslKeyType", &self.key_type),
        ] {
            // curl takes an empty type for PEM.
            if let Some(value) = value
                && !value.is_empty()
                && !value.eq_ignore_ascii_case(b"PEM")
            {
                return Err(Failure::Unsupported(format!(
                    "{setting} with another type than PEM"
                )));
            }
        }
        if self.password_protected {
            return Err(Failure::Unsupported(
                "http.sslCertPasswordProtected, as the HTTP client reads no encrypted keys".into(),
            ));
        }
        let (cert_path, cert) = read("http.sslCert", cert, base)?;
        let certificates = certificates("http.sslCert", &cert_path, &cert)?;
        let (setting, key_path, key) = match &self.key {
            Some(key) => {
                let (path, key) = read("http.sslKey", key, base)?;
                ("http.sslKey", path, key)
            }
            None => ("http.sslCert", cert_path, cert),
        };
        let key = match Key::find(&key) {
            Some(Key::Encrypted) => {
                return Err(Failure::Unsupported(format!(
                    "the encrypted key in {}, which {setting} names",
                    key_path.display()
                )));
            }
            Some(key) => key,
            None => {
                return Err(Failure::Configure(format!(
                    "{setting} names {}, which has no private key in PEM",
                    key_path.display()
                )));
            }
        };
        material.identity = Some((certificates, key));
        material.settings.push("http.sslCert");
        Ok(())
    }

    /// Fail where git fails whatever the URL is: with `http.sslBackend=schannel` on another system
    /// than Windows. Other names depend on how curl was built, and are not checked.
    pub(crate) fn check_backend(&self, windows: bool) -> Result<(), String> {
        match &self.backend {
            Some(backend) if !windows && backend.eq_ignore_ascii_case(b"schannel") => Err(
                "http.sslBackend=schannel, which git has on Windows only and fails on elsewhere"
                    .into(),
            ),
            _ => Ok(()),
        }
    }
}

/// The path git reads from the value of `http.<key>` (`git_config_pathname`): `None` for an
/// optional one that is missing, which also takes back an earlier value.
fn locate(key: &str, value: &BStr, base: Option<&Path>) -> Result<Option<Location>, String> {
    let (value, optional) = match value.strip_prefix(b":(optional)") {
        Some(rest) => (rest.as_bstr(), true),
        None => (value, false),
    };
    if value.starts_with(b"%(prefix)/") {
        return Ok(Some(Location::BelowPrefix));
    }
    if value.is_empty() {
        return Ok((!optional).then(|| Location::Path(PathBuf::new())));
    }
    let path = git_config::expand_path(value)
        .ok_or_else(|| format!("a path of http.{key} that git cannot expand"))?;
    if optional {
        // git fails on other errors than this one (`is_missing_file`).
        match std::fs::metadata(from_base(base, &path)) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                let path = path.display();
                return Err(format!(
                    "http.{key} names {path}, which cannot be read: {err}"
                ));
            }
            Ok(_) => {}
        }
    }
    Ok(Some(Location::Path(path)))
}

fn from_base(base: Option<&Path>, path: &Path) -> PathBuf {
    match base {
        // Joining an empty path would name the base itself.
        Some(base) if !path.as_os_str().is_empty() => base.join(path),
        _ => path.to_owned(),
    }
}

/// The path that `setting` names, which must not be empty.
fn resolve(setting: &str, location: &Location, base: Option<&Path>) -> Result<PathBuf, Failure> {
    match location {
        Location::BelowPrefix => Err(Failure::Unsupported(format!(
            "{setting} below %(prefix)/, where git is installed, which is not known"
        ))),
        Location::Path(path) if path.as_os_str().is_empty() => {
            Err(Failure::Configure(format!("{setting} is empty")))
        }
        Location::Path(path) => Ok(from_base(base, path)),
    }
}

fn read(
    setting: &str,
    location: &Location,
    base: Option<&Path>,
) -> Result<(PathBuf, Vec<u8>), Failure> {
    let path = resolve(setting, location, base)?;
    match std::fs::read(&path) {
        Ok(content) => Ok((path, content)),
        Err(err) => Err(Failure::Configure(format!(
            "{setting} names {}, which cannot be read: {err}",
            path.display()
        ))),
    }
}

/// The certificates in the file that `setting` names, which must have one.
fn certificates(setting: &str, path: &Path, content: &[u8]) -> Result<Vec<Vec<u8>>, Failure> {
    let found = tls::certificates(content);
    let what = match &found {
        Some(found) if !found.is_empty() => return Ok(found.clone()),
        Some(_) => "has no certificate in PEM (BEGIN CERTIFICATE)",
        None => "ends within a certificate",
    };
    Err(Failure::Configure(format!(
        "{setting} names {}, which {what}",
        path.display()
    )))
}

/// The certificates in the files of a directory that OpenSSL finds there, which are named by a
/// hash and a number without gaps: `<8 hexadecimal digits>.0`, `.1` and so on. Whether the name is
/// the hash of the certificate is not checked. A directory or files that cannot be read count as
/// having none, as with OpenSSL.
fn hashed(
    setting: &str,
    location: &Location,
    base: Option<&Path>,
) -> Result<Vec<Vec<u8>>, Failure> {
    let directory = resolve(setting, location, base)?;
    let mut hashes: Vec<String> = std::fs::read_dir(&directory)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let name = entry.ok()?.file_name().into_string().ok()?;
            let hash = name.strip_suffix(".0")?;
            let is_hash =
                hash.len() == 8 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            is_hash.then(|| hash.to_owned())
        })
        .collect();
    hashes.sort();
    let mut found = Vec::new();
    for hash in hashes {
        let files = (0..).map_while(|number| {
            let path = directory.join(format!("{hash}.{number}"));
            std::fs::read(path).ok()
        });
        found.extend(
            files
                .filter_map(|content| tls::certificates(&content))
                .flatten(),
        );
    }
    Ok(found)
}

/// The name of a section and of its subsection.
type Section<'a> = (&'a str, Option<&'a str>);

const HTTP: Section<'_> = ("http", None);

/// The variables that gix writes to sections of its own in the configuration, by section and key.
const VARIABLES: &[(Section<'_>, &str, &[&str])] = &[
    (HTTP, "lowspeedlimit", &["GIT_HTTP_LOW_SPEED_LIMIT"]),
    (HTTP, "lowspeedtime", &["GIT_HTTP_LOW_SPEED_TIME"]),
    (HTTP, "useragent", &["GIT_HTTP_USER_AGENT"]),
    (HTTP, "sslcainfo", &["GIT_SSL_CAINFO"]),
    (HTTP, "sslversion", &["GIT_SSL_VERSION"]),
    (GIX_HTTP, "sslnoverify", &["GIT_SSL_NO_VERIFY"]),
    (GIX_HTTP, "proxy", &["http_proxy"]),
    (GIX_HTTP, "allproxy", &["ALL_PROXY", "all_proxy"]),
    (GIX_HTTP, "noproxy", &["NO_PROXY", "no_proxy"]),
    (GIX_HTTP, "proxyauthmethod", &["GIT_HTTP_PROXY_AUTHMETHOD"]),
    (GIX_HTTPS, "proxy", &["HTTPS_PROXY", "https_proxy"]),
];

const GIX_HTTP: Section<'_> = ("gitoxide", Some("http"));
const GIX_HTTPS: Section<'_> = ("gitoxide", Some("https"));

/// Whether the value of a key in a section with `meta` is that of a variable, as gix read it.
///
/// The source of the section does not tell: `config_snapshot_mut()` writes to the last section of
/// a name, which is the one of the variables if there is any. What a caller writes there is
/// configuration, whether variables are set or not.
pub(crate) fn is_variable(
    meta: &gix::config::file::Metadata,
    section: Section<'_>,
    key: &str,
    value: Option<&BString>,
    var: &dyn Fn(&str) -> Option<OsString>,
) -> bool {
    meta.source == Source::EnvOverride
        && VARIABLES
            .iter()
            .filter(|(other, other_key, _)| *other == section && *other_key == key)
            .flat_map(|(_, _, names)| *names)
            .any(|name| {
                var(name)
                    .and_then(|set| gix::path::os_string_into_bstring(set).ok())
                    .is_some_and(|set| Some(&set) == value)
            })
}

/// A value, `None` for a key without one.
type Value = Option<BString>;

/// The values of `<section>.<subsection>.<key>` from sections of which `source` is true, and
/// whether each is from a variable.
fn values(
    config: &gix::config::File,
    section: Section<'_>,
    key: &str,
    source: Source,
    var: &dyn Fn(&str) -> Option<OsString>,
) -> Result<Vec<(Value, bool)>, String> {
    let mut found = Vec::new();
    for part in config.sections_by_name(section.0).into_iter().flatten() {
        if part.meta().source != source
            || part.header().subsection_name() != section.1.map(Into::into)
        {
            continue;
        }
        for entry in git_config::entries(&part)? {
            if entry.key == key {
                let variable = is_variable(part.meta(), section, key, entry.value.as_ref(), var);
                found.push((entry.value, variable));
            }
        }
    }
    Ok(found)
}

/// What a setting of gix says that takes the place of variables.
enum Given {
    /// The value that the caller gives, which is not that of a variable.
    Caller(Value),
    /// The values of the variables that are set, of which the last one counts.
    Variables(Vec<Value>),
}

/// The value of `gitoxide.<subsection>.<key>`, which gix reads from variables.
///
/// What the caller gives counts more than variables: first what is written to the snapshot of an
/// open repository, then overrides at its opening. git does not know the setting, so one in a file
/// is not read.
fn given(
    config: &gix::config::File,
    subsection: &str,
    key: &str,
    var: &dyn Fn(&str) -> Option<OsString>,
) -> Result<Given, String> {
    let all = |source| values(config, ("gitoxide", Some(subsection)), key, source, var);
    let mut variables = all(Source::EnvOverride)?;
    if let Some((value, _)) = variables.pop_if(|(_, variable)| !*variable) {
        return Ok(Given::Caller(value));
    }
    for source in [Source::Api, Source::Cli] {
        if let Some((value, _)) = all(source)?.pop() {
            return Ok(Given::Caller(value));
        }
    }
    let variables = variables.into_iter().map(|(value, _)| value);
    Ok(Given::Variables(variables.collect()))
}

/// Whether `GIT_SSL_NO_VERIFY` turns verification off, which gix has as
/// `gitoxide.http.sslNoVerify`.
///
/// For git, the variable counts whatever its value is. A value that the caller gives is the boolean
/// it says it is.
fn no_verify(
    config: &gix::config::File,
    var: &dyn Fn(&str) -> Option<OsString>,
) -> Result<bool, String> {
    match given(config, "http", "sslnoverify", var)? {
        Given::Caller(value) => git_config::git_bool(value.as_ref().map(|value| value.as_bstr()))
            .ok_or_else(|| "a gitoxide.http.sslNoVerify that is not a boolean".into()),
        Given::Variables(values) => Ok(!values.is_empty()),
    }
}

/// Fail on a path in `http.<key>` that git cannot expand.
pub(crate) fn check_path(
    key: &str,
    value: Option<&BStr>,
    base: Option<&Path>,
) -> Result<(), String> {
    value.map_or(Ok(()), |value| locate(key, value, base).map(drop))
}

/// Refuse settings together with a proxy over https from the environment, where the choice of the
/// proxy is left to reqwest.
///
/// reqwest uses what it is given for the remote for the proxy too, and would send the credentials
/// of the proxy without verifying it where `http.sslVerify` is false. git has other settings for
/// it. Which variable applies to the remote is not looked at.
pub(crate) fn check_proxies(
    material: &Material,
    var: &dyn Fn(&str) -> Option<OsString>,
) -> Result<(), Failure> {
    const PROXIES: &[&str] = &[
        "https_proxy",
        "HTTPS_PROXY",
        "http_proxy",
        "HTTP_PROXY",
        "all_proxy",
        "ALL_PROXY",
    ];
    let secure = PROXIES.iter().find(|name| {
        var(name).is_some_and(|value| {
            let value = value.to_string_lossy();
            let scheme = value.trim_start().get(..8);
            scheme.is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
        })
    });
    match secure {
        Some(name) => Err(Failure::Unsupported(format!(
            "{} with a proxy over https, which {name} names: the HTTP client would use the \
             settings for the proxy too",
            material.settings.join(", ")
        ))),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests;

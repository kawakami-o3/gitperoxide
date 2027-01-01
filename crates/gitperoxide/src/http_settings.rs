//! The settings of git that say how the HTTP client verifies the remote and identifies itself:
//! `http.ssl*`, `http.pinnedPubkey` and the environment variables that take their place.
//!
//! [`Collected`] takes the values as they are chosen by URL. [`Collected::material()`] lays the
//! environment over them and reads the files, as git's `http_init` and `get_curl_handle` do, and
//! [`tls`] gives the result to the client.

pub(crate) mod tls;

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use gix::bstr::{BStr, BString, ByteSlice};
use gix::config::Source;

use crate::git_config;
use tls::{Key, Material};

/// What the operation says about how the settings apply.
pub(crate) struct Context<'a> {
    /// Where relative paths start: the top of the worktree, to which git changes before it reads
    /// files. `None` for the current directory, where git is without a worktree and in a clone.
    pub(crate) base: Option<&'a Path>,
    /// Neither follow nor refuse the settings of TLS.
    pub(crate) skip_tls: bool,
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
        if let Some(value) = last_from(config, "http", None, "sslcainfo", Source::EnvOverride)? {
            self.ca_info = Some(location(value.unwrap_or_default())?);
        }
        if let Some(value) = last_from(config, "http", None, "sslversion", Source::EnvOverride)? {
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
        if no_verify(config)? {
            self.verify = Some(false);
        }
        Ok(())
    }

    /// Read the files that the settings name, and find what the client needs. Empty if the
    /// settings leave it as it is.
    pub(crate) fn material(self, base: Option<&Path>, windows: bool) -> Result<Material, Failure> {
        // git compares the name as it is, unlike curl, which chooses the implementation.
        let schannel = self
            .backend
            .as_ref()
            .is_some_and(|backend| backend == "schannel");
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
            self.authorities(&mut material, base, schannel && windows)?;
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
            .filter(|_| !schannel || self.schannel_uses_ca_info);
        let path = self.ca_path.as_ref().filter(|_| !schannel);
        if let Some(info) = info {
            let (path, content) = read("http.sslCAInfo", info, base)?;
            let found = tls::blocks(&content, tls::is_certificate);
            if found.is_empty() {
                return Err(Failure::Configure(format!(
                    "http.sslCAInfo names {}, which has no certificate in PEM",
                    path.display()
                )));
            }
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
        let certificates = tls::blocks(&cert, tls::is_certificate);
        if certificates.is_empty() {
            return Err(Failure::Configure(format!(
                "http.sslCert names {}, which has no certificate in PEM",
                cert_path.display()
            )));
        }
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
    if optional && is_missing(&from_base(base, &path)) {
        return Ok(None);
    }
    Ok(Some(Location::Path(path)))
}

/// git's `is_missing_file`.
fn is_missing(path: &Path) -> bool {
    use std::io::ErrorKind;
    std::fs::metadata(path)
        .is_err_and(|err| matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory))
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

/// The certificates in the files of a directory that OpenSSL finds there, which are named by a
/// hash: `<8 hexadecimal digits>.<number>`. Whether the name is the hash of the certificate is not
/// checked. A directory or files that cannot be read count as having none, as with OpenSSL.
fn hashed(
    setting: &str,
    location: &Location,
    base: Option<&Path>,
) -> Result<Vec<Vec<u8>>, Failure> {
    let directory = resolve(setting, location, base)?;
    let mut files: Vec<PathBuf> = std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| {
            let name = path.file_name().and_then(|name| name.to_str());
            name.and_then(|name| name.split_once('.'))
                .is_some_and(|(hash, number)| {
                    hash.len() == 8
                        && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                        && !number.is_empty()
                        && number.bytes().all(|b| b.is_ascii_digit())
                })
        })
        .collect();
    files.sort();
    Ok(files
        .iter()
        .filter_map(|path| std::fs::read(path).ok())
        .flat_map(|content| tls::blocks(&content, tls::is_certificate))
        .collect())
}

/// The last value of `<name>.<subsection>.<key>` in sections from `source`: `Some(None)` if that
/// has no value.
fn last_from(
    config: &gix::config::File,
    name: &str,
    subsection: Option<&str>,
    key: &str,
    source: Source,
) -> Result<Option<Option<BString>>, String> {
    let mut last = None;
    for section in config.sections_by_name(name).into_iter().flatten() {
        if section.meta().source != source
            || section.header().subsection_name() != subsection.map(Into::into)
        {
            continue;
        }
        if let Some(entry) = git_config::entries(&section)?
            .into_iter()
            .rfind(|entry| entry.key == key)
        {
            last = Some(entry.value);
        }
    }
    Ok(last)
}

/// Whether `GIT_SSL_NO_VERIFY` turns verification off, which gix has as
/// `gitoxide.http.sslNoVerify`.
///
/// For git, the variable counts whatever its value is. An override by the caller is the boolean it
/// says it is, and counts more than the variable. git does not know the setting, so one in a file
/// is not read.
fn no_verify(config: &gix::config::File) -> Result<bool, String> {
    let last = |source| last_from(config, "gitoxide", Some("http"), "sslnoverify", source);
    for source in [Source::Api, Source::Cli] {
        if let Some(value) = last(source)? {
            return git_config::git_bool(value.as_ref().map(|value| value.as_bstr()))
                .ok_or_else(|| "a gitoxide.http.sslNoVerify that is not a boolean".into());
        }
    }
    Ok(last(Source::EnvOverride)?.is_some())
}

#[cfg(test)]
mod tests;

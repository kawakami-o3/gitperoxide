//! Giving certificates, keys and the like to the TLS implementation of the HTTP client.

use gix::bstr::ByteSlice;

use super::Failure;

/// What the settings of TLS ask for, read from the files they name.
///
/// There is no `Debug`, as it has a private key.
#[derive(Default)]
pub(crate) struct Material {
    /// Verify neither the certificate of the remote nor its name.
    pub(crate) accept_any_certificate: bool,
    /// Certificates to trust, each in PEM.
    pub(crate) authorities: Vec<Vec<u8>>,
    /// Whether to trust no others, such as those of the system.
    pub(crate) only_authorities: bool,
    /// The client certificate with its chain, each in PEM, and its key.
    pub(crate) identity: Option<(Vec<Vec<u8>>, Key)>,
    pub(crate) tls13_only: bool,
    /// The settings this comes from.
    pub(crate) settings: Vec<&'static str>,
}

impl Material {
    pub(crate) fn is_empty(&self) -> bool {
        self.settings.is_empty()
    }
}

/// A private key in PEM.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Key {
    Pkcs8(Vec<u8>),
    /// PKCS #1 or SEC 1, which have the algorithm in their name.
    Other(Vec<u8>),
    Encrypted,
}

impl Key {
    /// The first key in `content`, which is the one OpenSSL reads.
    pub(crate) fn find(content: &[u8]) -> Option<Key> {
        let block = blocks(content, |label| label.ends_with("PRIVATE KEY"))?
            .into_iter()
            .next()?;
        let text = String::from_utf8_lossy(&block);
        Some(
            if text.starts_with("-----BEGIN ENCRYPTED ") || text.contains("Proc-Type: 4,ENCRYPTED")
            {
                Key::Encrypted
            } else if text.starts_with("-----BEGIN PRIVATE KEY-----") {
                Key::Pkcs8(block)
            } else {
                Key::Other(block)
            },
        )
    }
}

/// The certificates in `content`, or `None` if it ends within one.
pub(crate) fn certificates(content: &[u8]) -> Option<Vec<Vec<u8>>> {
    // OpenSSL also reads the older label, which reqwest does not.
    let found = blocks(content, |label| {
        matches!(label, "CERTIFICATE" | "X509 CERTIFICATE")
    })?;
    let rename = |pem: Vec<u8>| pem.replace("X509 CERTIFICATE", "CERTIFICATE");
    Some(found.into_iter().map(rename).collect())
}

/// The blocks of PEM in `content` with a label that `wanted` accepts, each from its `BEGIN` line
/// to its `END` line, or `None` if one has no end. What is around them is a comment.
fn blocks(content: &[u8], wanted: impl Fn(&str) -> bool) -> Option<Vec<Vec<u8>>> {
    let mut found = Vec::new();
    let mut open: Option<(String, Vec<u8>)> = None;
    for line in content.split(|byte| *byte == b'\n') {
        let line = line.trim_ascii_end();
        if let Some(label) = boundary(line, "-----BEGIN ") {
            if open.is_some() {
                return None;
            }
            open = wanted(label).then(|| (format!("-----END {label}-----"), Vec::new()));
        }
        let Some((end, block)) = &mut open else {
            continue;
        };
        block.extend_from_slice(line);
        block.push(b'\n');
        if line == end.as_bytes() {
            found.extend(open.take().map(|(_, block)| block));
        }
    }
    open.is_none().then_some(found)
}

fn boundary<'a>(line: &'a [u8], start: &str) -> Option<&'a str> {
    std::str::from_utf8(line)
        .ok()?
        .strip_prefix(start)?
        .strip_suffix("-----")
}

/// A TLS implementation of reqwest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Backend {
    #[cfg_attr(
        not(any(test, feature = "rustls", feature = "rustls-no-provider")),
        allow(dead_code)
    )]
    Rustls,
    #[cfg_attr(not(any(test, feature = "native-tls")), allow(dead_code))]
    Native,
}

/// The implementation that the features of this crate choose. With several, it is the one that is
/// reqwest's default then. What other crates enable in reqwest cannot be told.
pub(crate) const BACKEND: Option<Backend> = if cfg!(feature = "native-tls") {
    Some(Backend::Native)
} else if cfg!(any(feature = "rustls", feature = "rustls-no-provider")) {
    Some(Backend::Rustls)
} else {
    None
};

/// Refuse what `backend` cannot do with `material`, which is not empty.
pub(crate) fn check(
    material: &Material,
    backend: Option<Backend>,
    macos: bool,
) -> Result<(), Failure> {
    let unsupported = |what: String| Err(Failure::Unsupported(what));
    match backend {
        None => unsupported(format!(
            "{} without a TLS feature of gitperoxide: enable rustls, rustls-no-provider or \
             native-tls, or pass over the setting with skip_tls_settings()",
            material.settings.join(", ")
        )),
        Some(Backend::Rustls) => Ok(()),
        Some(Backend::Native) => {
            if macos && material.tls13_only {
                // It would fail only once connected.
                return unsupported(
                    "http.sslVersion=tlsv1.3, which the native TLS of macOS does not have".into(),
                );
            }
            if matches!(material.identity, Some((_, Key::Other(_)))) {
                return unsupported(
                    "a key of http.sslCert or http.sslKey that is not in PKCS #8 (BEGIN PRIVATE \
                     KEY), which native TLS needs"
                        .into(),
                );
            }
            Ok(())
        }
    }
}

#[cfg(any(
    feature = "rustls",
    feature = "rustls-no-provider",
    feature = "native-tls"
))]
mod enabled {
    use reqwest::blocking::ClientBuilder;

    use super::{BACKEND, Backend, Key, Material, check};
    use crate::http_settings::Failure;

    /// The settings of TLS for a client.
    ///
    /// There is no `Debug`, as it has a private key.
    #[derive(Clone)]
    pub(crate) struct Client {
        accept_any_certificate: bool,
        authorities: Vec<reqwest::Certificate>,
        only_authorities: bool,
        identity: Option<reqwest::Identity>,
        tls13_only: bool,
    }

    impl Client {
        /// Check that a client can be built with `material`, which is not empty.
        pub(crate) fn new(material: Material) -> Result<Client, Failure> {
            check(&material, BACKEND, cfg!(target_os = "macos"))?;
            let settings = material.settings.join(", ");
            let failed =
                |reason: String| Failure::Configure(format!("{settings} cannot be used: {reason}"));
            let authorities = material
                .authorities
                .iter()
                .map(|pem| reqwest::Certificate::from_pem(pem))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|err| failed(chain(&err)))?;
            let identity = material
                .identity
                .map(|(certificates, key)| identity(&certificates.concat(), &key))
                .transpose()
                .map_err(|err| failed(chain(&err)))?;
            let client = Client {
                accept_any_certificate: material.accept_any_certificate,
                authorities,
                only_authorities: material.only_authorities,
                identity,
                tls13_only: material.tls13_only,
            };
            client.try_build().map_err(failed)?;
            Ok(client)
        }

        /// Build a client and drop it: whether certificates can be read and belong to the key
        /// shows only then, and later would be after the operation began.
        ///
        /// reqwest panics if this is done in an asynchronous runtime, which the caller may be in,
        /// so it has a thread of its own. It also panics without a crypto provider for rustls.
        fn try_build(&self) -> Result<(), String> {
            let client = self.clone();
            let built = std::thread::Builder::new()
                .name("gitperoxide-tls-settings".into())
                .spawn(move || {
                    client
                        .apply(ClientBuilder::new())
                        .build()
                        .map(drop)
                        .map_err(|err| chain(&err))
                })
                .map_err(|err| format!("no thread to check it on: {err}"))?;
            built.join().unwrap_or_else(|_| {
                Err(
                    "building a client panicked; with the feature rustls-no-provider, install a \
                     crypto provider before"
                        .into(),
                )
            })
        }

        pub(crate) fn apply(&self, mut builder: ClientBuilder) -> ClientBuilder {
            // Another crate may have made another implementation the default.
            builder = match BACKEND {
                #[cfg(feature = "native-tls")]
                Some(Backend::Native) => builder.tls_backend_native(),
                #[cfg(any(feature = "rustls", feature = "rustls-no-provider"))]
                Some(Backend::Rustls) => builder.tls_backend_rustls(),
                _ => builder,
            };
            if self.accept_any_certificate {
                // This includes the name, so that the caller can turn all of it on again by one
                // call.
                builder = builder.tls_danger_accept_invalid_certs(true);
            }
            if self.only_authorities {
                builder = builder.tls_certs_only(self.authorities.iter().cloned());
            } else if !self.authorities.is_empty() {
                builder = builder.tls_certs_merge(self.authorities.iter().cloned());
            }
            if let Some(identity) = &self.identity {
                builder = builder.identity(identity.clone());
            }
            if self.tls13_only {
                builder = builder.tls_version_min(reqwest::tls::Version::TLS_1_3);
            }
            builder
        }
    }

    fn identity(certificates: &[u8], key: &Key) -> reqwest::Result<reqwest::Identity> {
        let key: &[u8] = match key {
            Key::Pkcs8(pem) | Key::Other(pem) => pem,
            Key::Encrypted => &[],
        };
        #[cfg(feature = "native-tls")]
        return reqwest::Identity::from_pkcs8_pem(certificates, key);
        #[cfg(not(feature = "native-tls"))]
        reqwest::Identity::from_pem(&[certificates, key].concat())
    }

    /// The messages of `err` and its sources.
    fn chain(err: &dyn std::error::Error) -> String {
        let mut text = err.to_string();
        let mut source = err.source();
        while let Some(err) = source {
            text.push_str(": ");
            text.push_str(&err.to_string());
            source = err.source();
        }
        text
    }
}

#[cfg(not(any(
    feature = "rustls",
    feature = "rustls-no-provider",
    feature = "native-tls"
)))]
mod enabled {
    use reqwest::blocking::ClientBuilder;

    use super::{BACKEND, Material, check};
    use crate::http_settings::Failure;

    /// Without a TLS feature there is none: reqwest has nothing to give the settings to.
    #[derive(Clone)]
    pub(crate) enum Client {}

    impl Client {
        pub(crate) fn new(material: Material) -> Result<Client, Failure> {
            check(&material, BACKEND, cfg!(target_os = "macos"))?;
            Err(Failure::Unsupported(
                "settings of TLS without a TLS feature".into(),
            ))
        }

        pub(crate) fn apply(&self, _: ClientBuilder) -> ClientBuilder {
            match *self {}
        }
    }
}

pub(crate) use enabled::Client;

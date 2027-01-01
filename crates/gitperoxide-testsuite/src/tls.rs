//! A certificate authority made for one test, and the crypto provider the suite uses.
//!
//! The suite enables TLS through the feature `rustls-no-provider` with ring, so every TLS scenario
//! also checks that configuration.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Once};

use gitperoxide::push::ConfigureClientFn;
use gitperoxide::reqwest;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::WebPkiClientVerifier;

/// Install ring as rustls' default crypto provider, once per process.
///
/// reqwest's `rustls-no-provider` needs one before any client is built, even for `http://` URLs.
pub fn install_crypto_provider() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        // Another thread of the process may have installed one already, which is as good.
        ring_provider().install_default().ok();
    });
}

/// rustls' ring provider.
///
/// rustls deprecates it for lacking post-quantum key exchange, which does not matter on the
/// loopback interface; ring is what the suite checks, as the configuration without aws-lc.
#[allow(deprecated)]
fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// Configure a reqwest client to trust only the CA certificate in `ca_file`, and to use no proxy.
pub fn client_trusting(ca_file: &Path) -> Box<ConfigureClientFn> {
    let pem = std::fs::read(ca_file).expect("read CA certificate");
    Box::new(move |builder| {
        let ca = reqwest::Certificate::from_pem(&pem).expect("valid CA certificate");
        Ok(builder.no_proxy().tls_certs_only([ca]))
    })
}

/// A certificate authority, which signs the certificates of servers and clients.
pub struct TestCa {
    ca_file: PathBuf,
    ca_pem: String,
    ca_der: CertificateDer<'static>,
    hash: &'static str,
    issuer: rcgen::Issuer<'static, rcgen::KeyPair>,
}

/// How a TLS server differs from the usual one.
#[derive(Default)]
pub struct ServerOptions {
    /// Have a certificate for another host than the one the server is reached at.
    pub other_name: bool,
    /// Accept only clients with a certificate of the CA.
    pub client_certificates: bool,
    /// Speak only this version of TLS.
    pub version: Option<&'static rustls::SupportedProtocolVersion>,
}

impl TestCa {
    /// Create a CA and write its certificate to `dir` as `ca.crt`, for the git CLI.
    pub fn new(dir: &Path) -> TestCa {
        // OpenSSL's hash of a certificate depends on nothing but its subject.
        TestCa::create(dir.join("ca.crt"), "gitperoxide test CA", "6b4ca528")
    }

    /// Like [`TestCa::new()`], another CA in `other.crt`.
    pub fn other(dir: &Path) -> TestCa {
        TestCa::create(dir.join("other.crt"), "gitperoxide other CA", "c7f4ccff")
    }

    fn create(ca_file: PathBuf, name: &str, hash: &'static str) -> TestCa {
        let key = rcgen::KeyPair::generate().expect("generate CA key");
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).expect("CA params");
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, name);
        params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
            rcgen::KeyUsagePurpose::DigitalSignature,
        ];
        let certificate = params.self_signed(&key).expect("self-sign CA");
        let ca_pem = certificate.pem();
        std::fs::write(&ca_file, &ca_pem).expect("write CA certificate");
        TestCa {
            ca_file,
            ca_pem,
            ca_der: certificate.der().clone(),
            hash,
            issuer: rcgen::Issuer::new(params, key),
        }
    }

    /// The CA certificate in PEM, for `http.sslCAInfo`.
    pub fn ca_file(&self) -> &Path {
        &self.ca_file
    }

    /// The content of [`TestCa::ca_file()`].
    pub fn pem(&self) -> &str {
        &self.ca_pem
    }

    /// The name by which OpenSSL finds the CA certificate in a directory for `http.sslCAPath`.
    pub fn hashed_name(&self) -> String {
        format!("{}.0", self.hash)
    }

    /// A client certificate that the CA signed, and its key, in PEM.
    pub fn client_certificate(&self) -> (String, String) {
        let usage = rcgen::ExtendedKeyUsagePurpose::ClientAuth;
        let (certificate, key) = self.issue(&[], "client", usage);
        (certificate.pem(), key.serialize_pem())
    }

    fn issue(
        &self,
        hosts: &[&str],
        name: &str,
        usage: rcgen::ExtendedKeyUsagePurpose,
    ) -> (rcgen::Certificate, rcgen::KeyPair) {
        let key = rcgen::KeyPair::generate().expect("generate key");
        let hosts: Vec<String> = hosts.iter().map(|host| (*host).to_owned()).collect();
        let mut params = rcgen::CertificateParams::new(hosts).expect("certificate params");
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, name);
        params.extended_key_usages = vec![usage];
        let certificate = params
            .signed_by(&key, &self.issuer)
            .expect("sign certificate");
        (certificate, key)
    }

    pub(crate) fn server_config(&self, options: &ServerOptions) -> Arc<rustls::ServerConfig> {
        let (hosts, name): (&[&str], _) = match options.other_name {
            true => (&["other.example"], "other.example"),
            false => (&["127.0.0.1", "localhost"], "localhost"),
        };
        let usage = rcgen::ExtendedKeyUsagePurpose::ServerAuth;
        let (certificate, key) = self.issue(hosts, name, usage);
        let provider = Arc::new(ring_provider());
        let builder = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider));
        let builder = match options.version {
            Some(version) => builder.with_protocol_versions(&[version]),
            None => builder.with_safe_default_protocol_versions(),
        }
        .expect("TLS versions");
        let builder = if options.client_certificates {
            let mut roots = rustls::RootCertStore::empty();
            roots.add(self.ca_der.clone()).expect("valid CA");
            builder.with_client_cert_verifier(
                WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
                    .build()
                    .expect("client verifier"),
            )
        } else {
            builder.with_no_client_auth()
        };
        let config = builder
            .with_single_cert(
                vec![certificate.der().clone(), self.ca_der.clone()],
                PrivateKeyDer::Pkcs8(key.serialize_der().into()),
            )
            .expect("server certificate");
        Arc::new(config)
    }
}

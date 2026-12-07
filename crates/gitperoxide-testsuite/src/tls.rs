//! A certificate authority made for one test, and the crypto provider the suite uses.
//!
//! The suite enables TLS through reqwest's `rustls-no-provider` with ring, not through
//! gitperoxide's TLS features, so every TLS scenario also checks that configuration.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Once};

use gitperoxide::push::ConfigureClientFn;
use gitperoxide::reqwest;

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

/// A CA with a server certificate for `127.0.0.1` and `localhost` that it signed.
pub struct TestCa {
    ca_file: PathBuf,
    server_chain: Vec<rustls::pki_types::CertificateDer<'static>>,
    server_key: Vec<u8>,
}

impl TestCa {
    /// Create a CA and write its certificate to `dir` as `ca.crt`, for the git CLI.
    pub fn new(dir: &Path) -> TestCa {
        let ca_key = rcgen::KeyPair::generate().expect("generate CA key");
        let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).expect("CA params");
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca_params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "gitperoxide test CA");
        ca_params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
            rcgen::KeyUsagePurpose::DigitalSignature,
        ];
        let ca_cert = ca_params.self_signed(&ca_key).expect("self-sign CA");

        let server_key = rcgen::KeyPair::generate().expect("generate server key");
        let mut server_params =
            rcgen::CertificateParams::new(vec!["127.0.0.1".to_owned(), "localhost".to_owned()])
                .expect("server params");
        server_params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "localhost");
        server_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let issuer = rcgen::Issuer::new(ca_params, &ca_key);
        let server_cert = server_params
            .signed_by(&server_key, &issuer)
            .expect("sign server certificate");

        let ca_pem = ca_cert.pem();
        let ca_file = dir.join("ca.crt");
        std::fs::write(&ca_file, &ca_pem).expect("write CA certificate");
        TestCa {
            ca_file,
            server_chain: vec![server_cert.der().clone(), ca_cert.der().clone()],
            server_key: server_key.serialize_der(),
        }
    }

    /// The CA certificate in PEM, for `http.sslCAInfo`.
    pub fn ca_file(&self) -> &Path {
        &self.ca_file
    }

    pub(crate) fn server_config(&self) -> Arc<rustls::ServerConfig> {
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(self.server_key.clone().into());
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(ring_provider()))
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .with_no_client_auth()
            .with_single_cert(self.server_chain.clone(), key)
            .expect("server certificate");
        Arc::new(config)
    }
}

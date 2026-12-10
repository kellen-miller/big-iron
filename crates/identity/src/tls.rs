//! TLS settings. Every setting goes through [`provider`], which allows only TLS 1.3, the hybrid
//! key exchange `X25519MLKEM768`, two 256-bit cipher suites and ML-DSA-65 signatures. No
//! process-wide default provider is installed or relied on.

use std::sync::Arc;

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::aws_lc_rs::{cipher_suite, default_provider, kx_group};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::WebPkiClientVerifier;
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, RootCertStore, ServerConfig,
    SignatureScheme,
};

use crate::{
    AuthorityCertificate, AuthorityFingerprint, Identity, IdentityError, SERVER_NAME, sha256,
};

/// ML-DSA-65 is the only signature accepted, on certificates and in handshakes.
static ML_DSA_ONLY: WebPkiSupportedAlgorithms = WebPkiSupportedAlgorithms {
    all: &[webpki::aws_lc_rs::ML_DSA_65],
    mapping: &[(SignatureScheme::ML_DSA_65, &[webpki::aws_lc_rs::ML_DSA_65])],
};

/// The only application protocol offered: HTTP/2.
const H2: &[u8] = b"h2";

/// The one set of algorithms every TLS setting in this crate uses.
pub(crate) fn provider() -> Arc<CryptoProvider> {
    let mut provider = default_provider();
    provider.kx_groups = vec![kx_group::X25519MLKEM768];
    provider.cipher_suites = vec![
        cipher_suite::TLS13_AES_256_GCM_SHA384,
        cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
    ];
    provider.signature_verification_algorithms = ML_DSA_ONLY;
    Arc::new(provider)
}

/// A trust store holding one certificate.
pub(crate) fn roots(root: CertificateDer<'static>) -> Result<Arc<RootCertStore>, rustls::Error> {
    let mut roots = RootCertStore::empty();
    roots.add(root)?;
    Ok(Arc::new(roots))
}

impl Identity {
    /// Settings for serving the mainframe port. The server presents this identity's certificate
    /// followed by the authority's, speaks HTTP/2, and accepts clients with or without a
    /// certificate; a presented certificate must chain to the authority. Callers decide what an
    /// anonymous client may do.
    ///
    /// # Errors
    ///
    /// Fails if rustls refuses the certificates or the key.
    pub fn server_tls(&self) -> Result<Arc<ServerConfig>, IdentityError> {
        let provider = provider();
        let clients = WebPkiClientVerifier::builder_with_provider(
            roots(self.authority.der())?,
            Arc::clone(&provider),
        )
        .allow_unauthenticated()
        .build()?;
        let mut config = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(clients)
            .with_single_cert(
                vec![self.certificate.der(), self.authority.der()],
                self.key.tls(),
            )?;
        config.alpn_protocols = vec![H2.to_vec()];
        Ok(Arc::new(config))
    }

    /// Settings for calling another machine. The client presents this identity's certificate,
    /// trusts only the authority, offers HTTP/2 and checks the server against [`SERVER_NAME`]
    /// whatever address it dials.
    ///
    /// # Errors
    ///
    /// Fails if rustls refuses the certificate or the key.
    pub fn client_tls(&self) -> Result<Arc<ClientConfig>, IdentityError> {
        let mut config = ClientConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(ServerVerifier::trusting(&self.authority)))
            .with_client_auth_cert(vec![self.certificate.der()], self.key.tls())?;
        config.alpn_protocols = vec![H2.to_vec()];
        Ok(Arc::new(config))
    }
}

/// Settings for a joiner that knows only the authority's fingerprint from an enrollment string.
/// The client presents no certificate. The server must present at least two certificates, the
/// last one must hash to `authority`, and the server's own certificate must verify against it as
/// the only root, for the name [`SERVER_NAME`] and for use as a server.
///
/// # Errors
///
/// Fails if rustls refuses the protocol settings.
pub fn enrollment_tls(
    authority: &AuthorityFingerprint,
) -> Result<Arc<ClientConfig>, IdentityError> {
    let provider = provider();
    let verifier = ServerVerifier {
        trust: ServerTrust::Fingerprint(*authority),
        provider: Arc::clone(&provider),
    };
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.alpn_protocols = vec![H2.to_vec()];
    Ok(Arc::new(config))
}

/// Where a client finds the authority it checks the server against.
#[derive(Debug)]
enum ServerTrust {
    /// The client holds the authority's certificate.
    Authority(CertificateDer<'static>),
    /// The client knows only the fingerprint; the server must present the certificate last.
    Fingerprint(AuthorityFingerprint),
}

/// Checks a server's certificate against one authority, always for the name [`SERVER_NAME`] and
/// for use as a server, with the same ML-DSA-only algorithms as everywhere else. Both client
/// settings use it, so the pinned one is never the looser of the two.
#[derive(Debug)]
pub(crate) struct ServerVerifier {
    trust: ServerTrust,
    provider: Arc<CryptoProvider>,
}

impl ServerVerifier {
    pub(crate) fn trusting(authority: &AuthorityCertificate) -> ServerVerifier {
        ServerVerifier {
            trust: ServerTrust::Authority(authority.der()),
            provider: provider(),
        }
    }

    /// Verifies `end_entity` directly against the authority; any intermediates the server sent
    /// serve only to carry the pinned authority certificate.
    pub(crate) fn verify(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let authority = match &self.trust {
            ServerTrust::Authority(certificate) => certificate.clone(),
            ServerTrust::Fingerprint(expected) => {
                let presented = intermediates
                    .last()
                    .ok_or(rustls::Error::InvalidCertificate(
                        CertificateError::UnknownIssuer,
                    ))?;
                if sha256(presented.as_ref()) != expected.0 {
                    return Err(rustls::Error::InvalidCertificate(
                        CertificateError::UnknownIssuer,
                    ));
                }

                presented.clone().into_owned()
            }
        };

        let name = ServerName::try_from(SERVER_NAME)
            .map_err(|error| rustls::Error::General(error.to_string()))?;
        WebPkiServerVerifier::builder_with_provider(roots(authority)?, Arc::clone(&self.provider))
            .build()
            .map_err(|error| rustls::Error::General(error.to_string()))?
            .verify_server_cert(end_entity, &[], &name, &[], now)
    }
}

impl ServerCertVerifier for ServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        self.verify(end_entity, intermediates, now)
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General(
            "TLS 1.2 is never offered".to_owned(),
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

//! Real TLS handshakes over loopback TCP with the settings this crate builds.

use std::error::Error;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use big_iron_identity::{
    Authority, AuthorityCertificate, Identity, PendingIdentity, Role, SERVER_NAME, join_tls,
    peer_role,
};
use big_iron_proto::generated::bigiron::v1 as proto;
use rcgen::{
    BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    PKCS_ECDSA_P256_SHA256, PKCS_ML_DSA_65, SignatureAlgorithm,
};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::aws_lc_rs::{cipher_suite, default_provider, kx_group};
use rustls::crypto::{CryptoProvider, SupportedKxGroup, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, NamedGroup, PeerIncompatible,
    ProtocolVersion, ServerConfig, SignatureScheme,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The same algorithms the crate uses, for servers and clients the tests build themselves.
static ML_DSA_ONLY: WebPkiSupportedAlgorithms = WebPkiSupportedAlgorithms {
    all: &[webpki::aws_lc_rs::ML_DSA_65],
    mapping: &[(SignatureScheme::ML_DSA_65, &[webpki::aws_lc_rs::ML_DSA_65])],
};

/// What both ends saw on a connection that completed.
#[derive(Debug)]
struct Connected {
    /// The client's role as the server read it from the client's certificates.
    client_role: Option<Role>,
    /// Whether the client presented any certificate.
    client_presented: bool,
    /// The server's role as the client read it from the server's certificates.
    server_role: Option<Role>,
    version: Option<ProtocolVersion>,
    group: Option<NamedGroup>,
    alpn: Option<Vec<u8>>,
}

/// Why a connection did not complete: the TLS error each end reported, if it reported one.
#[derive(Debug)]
struct Refusal {
    client: Option<rustls::Error>,
    server: Option<rustls::Error>,
}

/// The rustls error inside a failed end of a connection.
fn tls_error<T>(result: &Result<T, io::Error>) -> Option<rustls::Error> {
    let error = result.as_ref().err()?.get_ref()?;
    error.downcast_ref::<rustls::Error>().cloned()
}

/// Serves one connection with `server` on a loopback port and dials it with `client` by IP
/// address. The inner result is `Ok` only when both ends finish the handshake and the client
/// reads the server's first bytes, so a refusal by either end is a `Refusal`.
async fn connect(
    client: Arc<ClientConfig>,
    server: Arc<ServerConfig>,
) -> TestResult<Result<Connected, Box<Refusal>>> {
    let limit = Duration::from_secs(10);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let serving = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await?;
        let mut tls = TlsAcceptor::from(server).accept(tcp).await?;
        let presented = tls.get_ref().1.peer_certificates().map(<[_]>::to_vec);
        tls.write_all(b"ok").await?;
        tls.shutdown().await?;
        Ok::<_, io::Error>(presented)
    });

    let dialing = async {
        let tcp = TcpStream::connect(address).await?;
        let dialed = ServerName::IpAddress(address.ip().into());
        let mut tls = TlsConnector::from(client).connect(dialed, tcp).await?;
        let mut reply = [0; 2];
        tls.read_exact(&mut reply).await?;
        Ok::<_, io::Error>(tls)
    };
    let dialed = tokio::time::timeout(limit, dialing).await?;
    let presented = tokio::time::timeout(limit, serving).await??;

    let (Ok(tls), Ok(presented)) = (&dialed, &presented) else {
        return Ok(Err(Box::new(Refusal {
            client: tls_error(&dialed),
            server: tls_error(&presented),
        })));
    };
    let connection = tls.get_ref().1;
    Ok(Ok(Connected {
        client_role: presented.as_deref().and_then(peer_role),
        client_presented: presented.as_ref().is_some_and(|chain| !chain.is_empty()),
        server_role: connection.peer_certificates().and_then(peer_role),
        version: connection.protocol_version(),
        group: connection
            .negotiated_key_exchange_group()
            .map(|group| group.name()),
        alpn: connection.alpn_protocol().map(<[u8]>::to_vec),
    }))
}

fn issue_identity(authority: &Authority, role: &Role) -> TestResult<Identity> {
    let pending = PendingIdentity::generate()?;
    let issued = authority.issue(&pending.public_key(), role)?;
    let certificate = authority.certificate().clone();
    let fingerprint = certificate.fingerprint();
    Ok(pending.complete(issued, certificate, &fingerprint)?)
}

fn machine(node: u64) -> Role {
    Role::Machine { node }
}

fn operator(name: &str) -> Role {
    Role::Operator {
        name: name.to_owned(),
    }
}

/// An authority certificate built from DER bytes through its serialized form.
fn authority_certificate(der: &[u8]) -> TestResult<AuthorityCertificate> {
    let text = serde_json::Value::String(URL_SAFE_NO_PAD.encode(der));
    Ok(serde_json::from_value(text)?)
}

fn test_provider(groups: Vec<&'static dyn SupportedKxGroup>) -> Arc<CryptoProvider> {
    let mut provider = default_provider();
    provider.kx_groups = groups;
    provider.cipher_suites = vec![
        cipher_suite::TLS13_AES_256_GCM_SHA384,
        cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
    ];
    provider.signature_verification_algorithms = ML_DSA_ONLY;
    Arc::new(provider)
}

/// A key, a certificate authority with path length 0, and its certificate, made with rcgen.
struct TestAuthority {
    der: CertificateDer<'static>,
    issuer: Issuer<'static, KeyPair>,
}

/// A certificate and its PKCS#8 private key.
struct TestLeaf {
    certificate: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
}

impl TestAuthority {
    fn new(algorithm: &'static SignatureAlgorithm) -> TestResult<TestAuthority> {
        let key = KeyPair::generate_for(algorithm)?;
        let mut params = CertificateParams::new(Vec::<String>::new())?;
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        let der = params.self_signed(&key)?.der().clone();
        Ok(TestAuthority {
            der,
            issuer: Issuer::new(params, key),
        })
    }

    /// A leaf for the DNS name `name` with the given usage.
    fn leaf(
        &self,
        algorithm: &'static SignatureAlgorithm,
        name: &str,
        usage: ExtendedKeyUsagePurpose,
    ) -> TestResult<TestLeaf> {
        let key = KeyPair::generate_for(algorithm)?;
        let mut params = CertificateParams::new(vec![name.to_owned()])?;
        params.extended_key_usages = vec![usage];
        let certificate = params.signed_by(&key, &self.issuer)?;
        Ok(TestLeaf {
            certificate: certificate.der().clone(),
            key: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        })
    }
}

/// A plain rustls server, not built by this crate, presenting `chain`.
fn plain_server(
    provider: Arc<CryptoProvider>,
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> TestResult<Arc<ServerConfig>> {
    let config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(chain, key)?;
    Ok(Arc::new(config))
}

fn unknown_issuer() -> rustls::Error {
    rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer)
}

/// Whether a certificate was refused for not allowing use as a server.
fn is_wrong_purpose(error: Option<&rustls::Error>) -> bool {
    matches!(
        error,
        Some(rustls::Error::InvalidCertificate(
            CertificateError::InvalidPurpose | CertificateError::InvalidPurposeContext { .. }
        ))
    )
}

/// Accepts any server certificate, so that only the other checks can fail.
#[derive(Debug)]
struct AcceptAnything;

impl ServerCertVerifier for AcceptAnything {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::ML_DSA_65,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ED25519,
        ]
    }
}

#[tokio::test]
async fn machines_of_one_authority_connect_both_ways_post_quantum() -> TestResult {
    let authority = Authority::create()?;
    let first = issue_identity(&authority, &machine(1))?;
    let second = issue_identity(&authority, &machine(2))?;

    for (server, client) in [(&first, &second), (&second, &first)] {
        let connected = connect(client.client_tls()?, server.server_tls()?)
            .await?
            .unwrap();
        assert_eq!(connected.client_role.as_ref(), Some(client.role()));
        assert_eq!(connected.server_role.as_ref(), Some(server.role()));
        assert_eq!(connected.version, Some(ProtocolVersion::TLSv1_3));
        assert_eq!(connected.group, Some(NamedGroup::X25519MLKEM768));
        assert_eq!(connected.alpn.as_deref(), Some(&b"h2"[..]));
    }

    Ok(())
}

#[tokio::test]
async fn operator_connects_to_a_machine() -> TestResult {
    let authority = Authority::create()?;
    let server = issue_identity(&authority, &machine(1))?;
    let client = issue_identity(&authority, &operator("ada"))?;

    let connected = connect(client.client_tls()?, server.server_tls()?)
        .await?
        .unwrap();
    assert_eq!(connected.client_role, Some(operator("ada")));
    assert_eq!(connected.server_role, Some(machine(1)));
    Ok(())
}

#[tokio::test]
async fn classical_key_exchange_is_refused() -> TestResult {
    let authority = Authority::create()?;
    let server = issue_identity(&authority, &machine(1))?;
    let classical = ClientConfig::builder_with_provider(test_provider(vec![kx_group::X25519]))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnything))
        .with_no_client_auth();

    let refused = connect(Arc::new(classical), server.server_tls()?)
        .await?
        .unwrap_err();
    assert_eq!(
        refused.server,
        Some(rustls::Error::PeerIncompatible(
            PeerIncompatible::NoKxGroupsInCommon
        ))
    );
    Ok(())
}

#[tokio::test]
async fn classical_signature_is_refused_even_when_pinned() -> TestResult {
    let classical = TestAuthority::new(&PKCS_ECDSA_P256_SHA256)?;
    let leaf = classical.leaf(
        &PKCS_ECDSA_P256_SHA256,
        SERVER_NAME,
        ExtendedKeyUsagePurpose::ServerAuth,
    )?;
    let mut provider = default_provider();
    provider.kx_groups = vec![kx_group::X25519MLKEM768];
    let server = plain_server(
        Arc::new(provider),
        vec![leaf.certificate, classical.der.clone()],
        leaf.key,
    )?;
    let fingerprint = authority_certificate(&classical.der)?.fingerprint();

    let refused = connect(join_tls(&fingerprint)?, server).await?.unwrap_err();
    assert_eq!(
        refused.server,
        Some(rustls::Error::PeerIncompatible(
            PeerIncompatible::NoSignatureSchemesInCommon
        ))
    );
    Ok(())
}

#[tokio::test]
async fn client_certificate_from_another_authority_is_refused() -> TestResult {
    let authority = Authority::create()?;
    let server = issue_identity(&authority, &machine(1))?;
    let stranger = TestAuthority::new(&PKCS_ML_DSA_65)?;
    let leaf = stranger.leaf(
        &PKCS_ML_DSA_65,
        SERVER_NAME,
        ExtendedKeyUsagePurpose::ClientAuth,
    )?;

    // The client accepts any server, so only the server's check of the client can fail.
    let intruder =
        ClientConfig::builder_with_provider(test_provider(vec![kx_group::X25519MLKEM768]))
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnything))
            .with_client_auth_cert(vec![leaf.certificate, stranger.der.clone()], leaf.key)?;

    let refused = connect(Arc::new(intruder), server.server_tls()?)
        .await?
        .unwrap_err();
    assert!(
        matches!(refused.server, Some(rustls::Error::InvalidCertificate(_))),
        "{refused:?}"
    );
    Ok(())
}

#[tokio::test]
async fn joiner_with_the_right_fingerprint_connects_anonymously() -> TestResult {
    let authority = Authority::create()?;
    let server = issue_identity(&authority, &machine(1))?;
    let fingerprint = authority.certificate().fingerprint();

    let connected = connect(join_tls(&fingerprint)?, server.server_tls()?)
        .await?
        .unwrap();
    assert!(!connected.client_presented);
    assert_eq!(connected.client_role, None);
    assert_eq!(connected.server_role, Some(machine(1)));
    assert_eq!(connected.version, Some(ProtocolVersion::TLSv1_3));
    assert_eq!(connected.group, Some(NamedGroup::X25519MLKEM768));
    assert_eq!(connected.alpn.as_deref(), Some(&b"h2"[..]));
    Ok(())
}

#[tokio::test]
async fn joiner_with_another_fingerprint_refuses_the_server() -> TestResult {
    let authority = Authority::create()?;
    let server = issue_identity(&authority, &machine(1))?;
    let other = Authority::create()?;

    let refused = connect(
        join_tls(&other.certificate().fingerprint())?,
        server.server_tls()?,
    )
    .await?
    .unwrap_err();
    assert_eq!(refused.client, Some(unknown_issuer()));
    Ok(())
}

#[tokio::test]
async fn pinned_client_insists_on_seeing_the_authority() -> TestResult {
    let authority = TestAuthority::new(&PKCS_ML_DSA_65)?;
    let leaf = authority.leaf(
        &PKCS_ML_DSA_65,
        SERVER_NAME,
        ExtendedKeyUsagePurpose::ServerAuth,
    )?;
    let provider = test_provider(vec![kx_group::X25519MLKEM768]);
    let fingerprint = authority_certificate(&authority.der)?.fingerprint();

    let both = plain_server(
        Arc::clone(&provider),
        vec![leaf.certificate.clone(), authority.der.clone()],
        leaf.key.clone_key(),
    )?;
    connect(join_tls(&fingerprint)?, both).await?.unwrap();

    let own_only = plain_server(provider, vec![leaf.certificate], leaf.key)?;
    let refused = connect(join_tls(&fingerprint)?, own_only)
        .await?
        .unwrap_err();
    assert_eq!(refused.client, Some(unknown_issuer()));
    Ok(())
}

#[tokio::test]
async fn pinned_client_checks_the_name_and_the_usage() -> TestResult {
    let authority = TestAuthority::new(&PKCS_ML_DSA_65)?;
    let provider = test_provider(vec![kx_group::X25519MLKEM768]);
    let fingerprint = authority_certificate(&authority.der)?.fingerprint();

    let misnamed = authority.leaf(
        &PKCS_ML_DSA_65,
        "elsewhere.example",
        ExtendedKeyUsagePurpose::ServerAuth,
    )?;
    let server = plain_server(
        Arc::clone(&provider),
        vec![misnamed.certificate, authority.der.clone()],
        misnamed.key,
    )?;
    let refused = connect(join_tls(&fingerprint)?, server).await?.unwrap_err();
    assert!(
        matches!(
            refused.client,
            Some(rustls::Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. }
            ))
        ),
        "{refused:?}"
    );

    let client_only = authority.leaf(
        &PKCS_ML_DSA_65,
        SERVER_NAME,
        ExtendedKeyUsagePurpose::ClientAuth,
    )?;
    let server = plain_server(
        provider,
        vec![client_only.certificate, authority.der.clone()],
        client_only.key,
    )?;
    let refused = connect(join_tls(&fingerprint)?, server).await?.unwrap_err();
    assert!(is_wrong_purpose(refused.client.as_ref()), "{refused:?}");
    Ok(())
}

#[tokio::test]
async fn client_trusting_another_authority_refuses_the_server() -> TestResult {
    let server = issue_identity(&Authority::create()?, &machine(1))?;
    let client = issue_identity(&Authority::create()?, &machine(2))?;

    let refused = connect(client.client_tls()?, server.server_tls()?)
        .await?
        .unwrap_err();
    assert!(
        matches!(refused.client, Some(rustls::Error::InvalidCertificate(_))),
        "{refused:?}"
    );
    Ok(())
}

#[tokio::test]
async fn operator_certificate_is_refused_as_a_server_certificate() -> TestResult {
    let authority = Authority::create()?;
    let pretender = issue_identity(&authority, &operator("ada"))?;
    let client = issue_identity(&authority, &machine(2))?;

    let refused = connect(client.client_tls()?, pretender.server_tls()?)
        .await?
        .unwrap_err();
    assert!(is_wrong_purpose(refused.client.as_ref()), "{refused:?}");

    let fingerprint = authority.certificate().fingerprint();
    let refused = connect(join_tls(&fingerprint)?, pretender.server_tls()?)
        .await?
        .unwrap_err();
    assert!(is_wrong_purpose(refused.client.as_ref()), "{refused:?}");
    Ok(())
}

#[tokio::test]
async fn restored_authority_issues_certificates_the_original_accepts() -> TestResult {
    let authority = Authority::create()?;
    let restored = Authority::try_from(proto::Authority::from(authority.clone()))?;
    assert_eq!(restored.certificate(), authority.certificate());

    let original = issue_identity(&authority, &machine(1))?;
    let newcomer = issue_identity(&restored, &machine(2))?;
    connect(newcomer.client_tls()?, original.server_tls()?)
        .await?
        .unwrap();
    connect(original.client_tls()?, newcomer.server_tls()?)
        .await?
        .unwrap();
    Ok(())
}

#[tokio::test]
async fn restored_identity_still_connects() -> TestResult {
    let authority = Authority::create()?;
    let server = issue_identity(&authority, &machine(1))?;
    let client = issue_identity(&authority, &operator("ada"))?;
    let restored: Identity = serde_json::from_str(&serde_json::to_string(&client)?)?;
    assert_eq!(restored.role(), client.role());
    assert_eq!(restored.authority(), client.authority());

    let connected = connect(restored.client_tls()?, server.server_tls()?)
        .await?
        .unwrap();
    assert_eq!(connected.client_role, Some(operator("ada")));
    Ok(())
}

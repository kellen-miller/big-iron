//! The identity types to and from their protobuf messages. Messages print their bytes in full
//! with `{:?}`, so these tests compare messages with `==` and never format one.

use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use big_iron_identity::{
    Authority, AuthorityCertificate, AuthorityFingerprint, Identity, IssuedCertificate, JoinCode,
    KeyDigest, PendingIdentity, PublicKey, Role, SERVER_NAME, WireError, WireFault, peer_role,
};
use big_iron_proto::generated::bigiron::v1 as proto;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ServerConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// Domain to message, through encoded bytes, and back to domain.
fn round_trip<T, M>(value: T) -> TestResult<T>
where
    M: buffa::Message + From<T>,
    T: TryFrom<M, Error = WireError>,
{
    let bytes = M::from(value).encode_to_vec();
    Ok(T::try_from(M::decode_from_slice(&bytes)?)?)
}

/// The encoded message of a value.
fn encoded<T, M>(value: T) -> Vec<u8>
where
    M: buffa::Message + From<T>,
{
    M::from(value).encode_to_vec()
}

/// Lowercase hex, as this crate shows digests.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Every way `text` might show `bytes`: hex in either case, the four base64 alphabets, and Rust's
/// list form. Only a leading window is used, so a match anywhere in the bytes is not required.
fn shows_bytes(text: &str, bytes: &[u8]) -> bool {
    let window = &bytes[..bytes.len().min(15)];
    if window.is_empty() {
        return false;
    }

    let listed = format!("{window:?}");
    let listed = listed.trim_end_matches(']');
    let forms = [
        hex(window),
        hex(window).to_uppercase(),
        STANDARD.encode(window),
        STANDARD_NO_PAD.encode(window),
        URL_SAFE.encode(window),
        URL_SAFE_NO_PAD.encode(window),
        listed.to_owned(),
    ];
    forms.iter().any(|form| text.contains(form.as_str()))
}

/// Asserts that a conversion failed in `field` for `fault`, and that neither the error's text nor
/// its `Debug` form shows `bytes`, the content of the refused field.
fn assert_refused<T>(result: Result<T, WireError>, field: &str, fault: WireFault, bytes: &[u8]) {
    let Some(error) = result.err() else {
        panic!("{field}: converted, expected {fault}");
    };
    assert_eq!(error.field, field, "{error}");
    assert_eq!(error.fault, fault, "{error}");
    assert!(error.to_string().contains(field), "{error}");
    assert!(
        !shows_bytes(&error.to_string(), bytes),
        "{field}: text shows the bytes"
    );
    assert!(
        !shows_bytes(&format!("{error:?}"), bytes),
        "{field}: Debug shows the bytes"
    );
}

fn length(expected: usize, actual: usize) -> WireFault {
    WireFault::Length { expected, actual }
}

/// `bytes` without its last byte, and with one more byte.
fn short_and_long(bytes: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let short = bytes[..bytes.len() - 1].to_vec();
    let mut long = bytes.to_vec();
    long.push(0);
    (short, long)
}

fn issue(authority: &Authority, role: &Role) -> TestResult<(PendingIdentity, IssuedCertificate)> {
    let pending = PendingIdentity::generate()?;
    let issued = authority.issue(&pending.public_key(), role)?;
    Ok((pending, issued))
}

fn issue_identity(authority: &Authority, role: &Role) -> TestResult<Identity> {
    let (pending, issued) = issue(authority, role)?;
    let certificate = authority.certificate().clone();
    let fingerprint = certificate.fingerprint();
    Ok(pending.complete(issued, certificate, &fingerprint)?)
}

/// Serves one TLS connection on a loopback port with `server` and dials it with `client`.
/// Returns the role the server read from the client's certificate.
async fn handshake(client: Arc<ClientConfig>, server: Arc<ServerConfig>) -> TestResult<Role> {
    let limit = Duration::from_secs(10);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let serving = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await?;
        let mut tls = TlsAcceptor::from(server).accept(tcp).await?;
        let role = tls.get_ref().1.peer_certificates().and_then(peer_role);
        tls.write_all(b"ok").await?;
        tls.shutdown().await?;
        Ok::<_, std::io::Error>(role)
    });

    let tcp = TcpStream::connect(address).await?;
    let mut tls = tokio::time::timeout(
        limit,
        TlsConnector::from(client).connect(ServerName::try_from(SERVER_NAME)?, tcp),
    )
    .await??;
    let mut reply = [0; 2];
    tokio::time::timeout(limit, tls.read_exact(&mut reply)).await??;
    let role = tokio::time::timeout(limit, serving).await???;
    Ok(role.ok_or("the client presented no role")?)
}

#[test]
fn certificates_round_trip() {
    let authority = Authority::create().unwrap();
    let certificate = authority.certificate().clone();
    let restored = round_trip::<_, proto::AuthorityCertificate>(certificate.clone()).unwrap();
    assert_eq!(restored, certificate);

    for role in [
        Role::Machine { node: 0 },
        Role::Machine { node: u64::MAX },
        Role::Operator {
            name: "ada".to_owned(),
        },
    ] {
        let (_, issued) = issue(&authority, &role).unwrap();
        let restored = round_trip::<_, proto::IssuedCertificate>(issued.clone()).unwrap();
        assert_eq!(restored, issued);
    }
}

#[test]
fn keys_digests_and_fingerprints_round_trip() {
    for _ in 0..8 {
        let key = PendingIdentity::generate().unwrap().public_key();
        let restored = round_trip::<_, proto::PublicKey>(key.clone()).unwrap();
        assert_eq!(restored, key);

        let digest = key.digest();
        assert_eq!(round_trip::<_, proto::KeyDigest>(digest).unwrap(), digest);
    }

    for text in [
        "0".repeat(64),
        "f".repeat(64),
        format!("{}01", "0".repeat(62)),
    ] {
        let digest: KeyDigest = text.parse().unwrap();
        assert_eq!(round_trip::<_, proto::KeyDigest>(digest).unwrap(), digest);
        let fingerprint: AuthorityFingerprint = text.parse().unwrap();
        assert_eq!(
            round_trip::<_, proto::AuthorityFingerprint>(fingerprint).unwrap(),
            fingerprint
        );
    }

    let fingerprint = Authority::create().unwrap().certificate().fingerprint();
    assert_eq!(
        round_trip::<_, proto::AuthorityFingerprint>(fingerprint).unwrap(),
        fingerprint
    );
}

#[test]
fn join_codes_round_trip() {
    // The smallest and largest codes, one bit at each end, and codes of real keys.
    let mut codes: Vec<JoinCode> = [
        "0000-0000-0000-0000-0000",
        "ZZZZ-ZZZZ-ZZZZ-ZZZZ-ZZZZ",
        "1000-0000-0000-0000-0000",
        "0000-0000-0000-0000-0001",
        "K7QF-2M9X-PTRA-4WZC-81DN",
    ]
    .iter()
    .map(|text| text.parse().unwrap())
    .collect();
    for _ in 0..16 {
        codes.push(
            PendingIdentity::generate()
                .unwrap()
                .public_key()
                .digest()
                .code(),
        );
    }

    for code in codes {
        assert_eq!(round_trip::<_, proto::JoinCode>(code).unwrap(), code);
    }
}

#[test]
fn join_code_is_the_first_100_bits_of_the_digest_in_13_bytes() {
    let digest = PendingIdentity::generate().unwrap().public_key().digest();
    let message = proto::JoinCode::from(digest.code());
    let digest_bytes = proto::KeyDigest::from(digest).sha256;

    assert_eq!(message.value.len(), 13);
    assert_eq!(message.value[..12], digest_bytes[..12]);
    assert_eq!(message.value[12], digest_bytes[12] & 0xf0);
}

#[tokio::test]
async fn authority_round_trips_and_its_certificates_pass_the_originals_tls() {
    let original = Authority::create().unwrap();
    let restored = round_trip::<_, proto::Authority>(original.clone()).unwrap();
    assert_eq!(
        encoded::<_, proto::Authority>(restored.clone()),
        encoded::<_, proto::Authority>(original.clone())
    );

    let server = issue_identity(&original, &Role::Machine { node: 1 }).unwrap();
    let operator = Role::Operator {
        name: "ada".to_owned(),
    };
    let client = issue_identity(&restored, &operator).unwrap();
    let seen = handshake(client.client_tls().unwrap(), server.server_tls().unwrap())
        .await
        .unwrap();
    assert_eq!(seen, operator);
}

#[test]
fn two_conversions_encode_to_the_same_bytes() {
    let authority = Authority::create().unwrap();
    let (pending, issued) = issue(&authority, &Role::Machine { node: 5 }).unwrap();
    let key = pending.public_key();
    let certificate = authority.certificate().clone();

    assert_eq!(
        encoded::<_, proto::Authority>(authority.clone()),
        encoded::<_, proto::Authority>(authority)
    );
    assert_eq!(
        encoded::<_, proto::AuthorityCertificate>(certificate.clone()),
        encoded::<_, proto::AuthorityCertificate>(certificate.clone())
    );
    assert_eq!(
        encoded::<_, proto::AuthorityFingerprint>(certificate.fingerprint()),
        encoded::<_, proto::AuthorityFingerprint>(certificate.fingerprint())
    );
    assert_eq!(
        encoded::<_, proto::IssuedCertificate>(issued.clone()),
        encoded::<_, proto::IssuedCertificate>(issued)
    );
    assert_eq!(
        encoded::<_, proto::PublicKey>(key.clone()),
        encoded::<_, proto::PublicKey>(key.clone())
    );
    assert_eq!(
        encoded::<_, proto::KeyDigest>(key.digest()),
        encoded::<_, proto::KeyDigest>(key.digest())
    );
    assert_eq!(
        encoded::<_, proto::JoinCode>(key.digest().code()),
        encoded::<_, proto::JoinCode>(key.digest().code())
    );
}

#[test]
fn fixed_length_fields_refuse_one_byte_short_and_long() {
    let key = PendingIdentity::generate().unwrap().public_key();
    let fingerprint = Authority::create().unwrap().certificate().fingerprint();

    let raw = proto::PublicKey::from(key.clone()).raw;
    let (short, long) = short_and_long(&raw);
    for bytes in [short, long] {
        let fault = length(1952, bytes.len());
        let message = proto::PublicKey {
            raw: bytes.clone(),
            ..Default::default()
        };
        assert_refused(PublicKey::try_from(message), "PublicKey.raw", fault, &bytes);
    }

    let sha256 = proto::KeyDigest::from(key.digest()).sha256;
    let (short, long) = short_and_long(&sha256);
    for bytes in [short, long] {
        let fault = length(32, bytes.len());
        let message = proto::KeyDigest {
            sha256: bytes.clone(),
            ..Default::default()
        };
        assert_refused(
            KeyDigest::try_from(message),
            "KeyDigest.sha256",
            fault,
            &bytes,
        );
    }

    let sha256 = proto::AuthorityFingerprint::from(fingerprint).sha256;
    let (short, long) = short_and_long(&sha256);
    for bytes in [short, long] {
        let fault = length(32, bytes.len());
        let message = proto::AuthorityFingerprint {
            sha256: bytes.clone(),
            ..Default::default()
        };
        let field = "AuthorityFingerprint.sha256";
        assert_refused(
            AuthorityFingerprint::try_from(message),
            field,
            fault,
            &bytes,
        );
    }

    let value = proto::JoinCode::from(key.digest().code()).value;
    let (short, long) = short_and_long(&value);
    for bytes in [short, long] {
        let fault = length(13, bytes.len());
        let message = proto::JoinCode {
            value: bytes.clone(),
            ..Default::default()
        };
        assert_refused(JoinCode::try_from(message), "JoinCode.value", fault, &bytes);
    }
}

#[test]
fn certificates_refuse_bytes_that_are_not_one_der_certificate() {
    let authority = Authority::create().unwrap();
    let (_, issued) = issue(&authority, &Role::Machine { node: 1 }).unwrap();
    let authority_der = proto::AuthorityCertificate::from(authority.certificate().clone()).der;
    let issued_der = proto::IssuedCertificate::from(issued).der;

    let (short, long) = short_and_long(&authority_der);
    for bytes in [short, long, b"not a certificate".to_vec()] {
        let message = proto::AuthorityCertificate {
            der: bytes.clone(),
            ..Default::default()
        };
        assert_refused(
            AuthorityCertificate::try_from(message),
            "AuthorityCertificate.der",
            WireFault::NotCertificate,
            &bytes,
        );
    }

    let (short, long) = short_and_long(&issued_der);
    for bytes in [short, long, b"not a certificate".to_vec()] {
        let message = proto::IssuedCertificate {
            der: bytes.clone(),
            ..Default::default()
        };
        assert_refused(
            IssuedCertificate::try_from(message),
            "IssuedCertificate.der",
            WireFault::NotCertificate,
            &bytes,
        );
    }
}

#[test]
fn authority_refuses_a_key_that_is_short_long_or_not_a_key() {
    let message = proto::Authority::from(Authority::create().unwrap());
    let (short, long) = short_and_long(&message.private_key);
    for bytes in [short, long, b"not a key".to_vec()] {
        let mut changed = message.clone();
        changed.private_key.clone_from(&bytes);
        assert_refused(
            Authority::try_from(changed),
            "Authority.private_key",
            WireFault::NotKey,
            &bytes,
        );
    }
}

#[test]
fn authority_refuses_the_key_of_another_authority() {
    let first = proto::Authority::from(Authority::create().unwrap());
    let second = proto::Authority::from(Authority::create().unwrap());
    let mixed = proto::Authority {
        certificate: first.certificate,
        private_key: second.private_key.clone(),
        ..Default::default()
    };
    assert_refused(
        Authority::try_from(mixed),
        "Authority.private_key",
        WireFault::NotCertificatesKey,
        &second.private_key,
    );
}

#[test]
fn authority_refuses_a_certificate_that_is_not_der() {
    let mut message = proto::Authority::from(Authority::create().unwrap());
    let bytes = b"not a certificate".to_vec();
    message.certificate = proto::AuthorityCertificate {
        der: bytes.clone(),
        ..Default::default()
    }
    .into();
    assert_refused(
        Authority::try_from(message),
        "AuthorityCertificate.der",
        WireFault::NotCertificate,
        &bytes,
    );
}

#[test]
fn join_code_refuses_each_unused_bit() {
    let code: JoinCode = "ZZZZ-ZZZZ-ZZZZ-ZZZZ-ZZZZ".parse().unwrap();
    let value = proto::JoinCode::from(code).value;
    assert_eq!(value[12], 0xf0);

    for bit in 0..4 {
        let mut bytes = value.clone();
        bytes[12] |= 1 << bit;
        let message = proto::JoinCode {
            value: bytes.clone(),
            ..Default::default()
        };
        assert_refused(
            JoinCode::try_from(message),
            "JoinCode.value",
            WireFault::UnusedBits,
            &bytes,
        );
    }
}

#[test]
fn empty_messages_are_refused() {
    let empty: &[u8] = &[];
    assert_refused(
        AuthorityCertificate::try_from(proto::AuthorityCertificate::default()),
        "AuthorityCertificate.der",
        WireFault::NotCertificate,
        empty,
    );
    assert_refused(
        AuthorityFingerprint::try_from(proto::AuthorityFingerprint::default()),
        "AuthorityFingerprint.sha256",
        length(32, 0),
        empty,
    );
    assert_refused(
        PublicKey::try_from(proto::PublicKey::default()),
        "PublicKey.raw",
        length(1952, 0),
        empty,
    );
    assert_refused(
        KeyDigest::try_from(proto::KeyDigest::default()),
        "KeyDigest.sha256",
        length(32, 0),
        empty,
    );
    assert_refused(
        IssuedCertificate::try_from(proto::IssuedCertificate::default()),
        "IssuedCertificate.der",
        WireFault::NotCertificate,
        empty,
    );
    assert_refused(
        Authority::try_from(proto::Authority::default()),
        "Authority.certificate",
        WireFault::Missing,
        empty,
    );
    assert_refused(
        JoinCode::try_from(proto::JoinCode::default()),
        "JoinCode.value",
        length(13, 0),
        empty,
    );

    // A certificate alone, with no key.
    let alone = proto::Authority {
        certificate: proto::AuthorityCertificate::from(
            Authority::create().unwrap().certificate().clone(),
        )
        .into(),
        ..Default::default()
    };
    assert_refused(
        Authority::try_from(alone),
        "Authority.private_key",
        WireFault::NotKey,
        empty,
    );
}

#[test]
fn authority_debug_does_not_show_the_private_key() {
    let authority = Authority::create().unwrap();
    let key = proto::Authority::from(authority.clone()).private_key;
    assert!(key.len() > 32, "the key is {} bytes", key.len());

    let shown = format!("{authority:?}");
    assert!(!shows_bytes(&shown, &key));
    // Windows from the middle and the end of the key, too.
    assert!(!shows_bytes(&shown, &key[key.len() / 2..]));
    assert!(!shows_bytes(&shown, &key[key.len() - 15..]));
    let full = [
        hex(&key),
        STANDARD.encode(&key),
        STANDARD_NO_PAD.encode(&key),
        URL_SAFE.encode(&key),
        URL_SAFE_NO_PAD.encode(&key),
    ];
    assert!(full.iter().all(|form| !shown.contains(form.as_str())));
}

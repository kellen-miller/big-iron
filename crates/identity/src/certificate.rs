//! The mainframe's authority, the certificates it issues, and the identities that hold them.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, PKCS_ML_DSA_65, PublicKeyData, SanType, SerialNumber,
    SignatureAlgorithm,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, UnixTime};
use rustls::server::WebPkiClientVerifier;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use x509_parser::extensions::GeneralName;

use crate::tls::{self, ServerVerifier};
use crate::{
    IdentityError, SERVER_NAME, deserialize_text, random, read_hex, sha256, unix_now, write_hex,
};

/// The length of a raw ML-DSA-65 public key.
const PUBLIC_KEY_LEN: usize = 1952;
const LONGEST_OPERATOR_NAME: usize = 64;
const MACHINE_URI: &str = "urn:big-iron:machine:";
const OPERATOR_URI: &str = "urn:big-iron:operator:";
const AUTHORITY_NAME: &str = "big-iron mainframe authority";
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// Ten years, counting the leap days. There is no rotation in plan 1.
const VALIDITY: Duration = Duration::from_secs(3652 * 24 * 60 * 60);

/// What a certificate holder is.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Role {
    Machine { node: u64 },
    Operator { name: String },
}

impl Role {
    /// The URI name a certificate for this role carries.
    fn uri(&self) -> String {
        match self {
            Role::Machine { node } => format!("{MACHINE_URI}{node}"),
            Role::Operator { name } => format!("{OPERATOR_URI}{name}"),
        }
    }

    /// Reads a role back from a certificate's URI name; `None` for any other text.
    fn from_uri(uri: &str) -> Option<Role> {
        if let Some(node) = uri.strip_prefix(MACHINE_URI) {
            let parsed: u64 = node.parse().ok()?;
            // Only the canonical spelling: no sign and no leading zeros.
            return (parsed.to_string() == node).then_some(Role::Machine { node: parsed });
        }

        let name = uri.strip_prefix(OPERATOR_URI)?;
        is_operator_name(name).then(|| Role::Operator {
            name: name.to_owned(),
        })
    }
}

/// Whether `name` may name an operator: 1 to 64 ASCII letters, digits, `-` and `_`.
#[must_use]
pub fn is_operator_name(name: &str) -> bool {
    (1..=LONGEST_OPERATOR_NAME).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// The DER bytes of the authority's self-signed certificate.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AuthorityCertificate(#[serde(with = "crate::base64url")] pub(crate) Vec<u8>);

impl AuthorityCertificate {
    /// The SHA-256 of the certificate, which a join address carries.
    #[must_use]
    pub fn fingerprint(&self) -> AuthorityFingerprint {
        AuthorityFingerprint(sha256(&self.0))
    }

    pub(crate) fn der(&self) -> CertificateDer<'static> {
        CertificateDer::from(self.0.clone())
    }
}

impl fmt::Debug for AuthorityCertificate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AuthorityCertificate({})", self.fingerprint())
    }
}

/// The SHA-256 of the authority's certificate. A machine prints it when it founds a mainframe.
/// Its one text form, also in JSON, is 64 lowercase hex digits; reading accepts either case.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AuthorityFingerprint(pub(crate) [u8; 32]);

impl fmt::Display for AuthorityFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(f, &self.0)
    }
}

impl FromStr for AuthorityFingerprint {
    type Err = IdentityError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        read_hex(text).map(AuthorityFingerprint)
    }
}

impl Serialize for AuthorityFingerprint {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for AuthorityFingerprint {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserialize_text(deserializer)
    }
}

/// A raw ML-DSA-65 public key, exactly 1952 bytes. A joiner sends this instead of a signing
/// request; a certificate for a key the sender does not hold is useless to it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PublicKey(#[serde(with = "crate::base64url")] pub(crate) [u8; PUBLIC_KEY_LEN]);

impl PublicKey {
    /// The SHA-256 of the key, which the mainframe records when it admits the key.
    #[must_use]
    pub fn digest(&self) -> KeyDigest {
        KeyDigest(sha256(&self.0))
    }
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PublicKey({})", self.digest())
    }
}

/// Lets rcgen put a bare public key into a certificate without a signing request, without
/// showing rcgen in this crate's public interface.
struct BareKey<'a>(&'a PublicKey);

impl PublicKeyData for BareKey<'_> {
    fn der_bytes(&self) -> &[u8] {
        &self.0.0
    }

    fn algorithm(&self) -> &'static SignatureAlgorithm {
        &PKCS_ML_DSA_65
    }
}

/// The SHA-256 of a public key: the key's fingerprint. Its one text form, also in JSON, is 64
/// lowercase hex digits; reading accepts either case. Its first 100 bits are the key's join code.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KeyDigest(pub(crate) [u8; 32]);

impl fmt::Display for KeyDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(f, &self.0)
    }
}

impl FromStr for KeyDigest {
    type Err = IdentityError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        read_hex(text).map(KeyDigest)
    }
}

impl Serialize for KeyDigest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for KeyDigest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserialize_text(deserializer)
    }
}

/// The DER bytes of a certificate the authority issued.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct IssuedCertificate(#[serde(with = "crate::base64url")] pub(crate) Vec<u8>);

impl IssuedCertificate {
    pub(crate) fn der(&self) -> CertificateDer<'static> {
        CertificateDer::from(self.0.clone())
    }
}

impl fmt::Debug for IssuedCertificate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "IssuedCertificate({} bytes)", self.0.len())
    }
}

/// An ML-DSA-65 private key in PKCS#8 form. Its `Debug` output never includes the bytes.
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct PrivateKey(#[serde(with = "crate::base64url")] pub(crate) Vec<u8>);

impl PrivateKey {
    fn generate() -> Result<PrivateKey, IdentityError> {
        Ok(PrivateKey(
            KeyPair::generate_for(&PKCS_ML_DSA_65)?.serialize_der(),
        ))
    }

    /// Reads the key. The bytes must be exactly one DER document: the key library itself would
    /// accept bytes after it, and then two different byte strings would be the same key.
    fn key_pair(&self) -> Result<KeyPair, IdentityError> {
        if !matches!(x509_parser::der_parser::parse_der(&self.0), Ok(([], _))) {
            return Err(IdentityError::Key("not one DER document".to_owned()));
        }

        let der = PrivatePkcs8KeyDer::from(self.0.as_slice());
        KeyPair::from_pkcs8_der_and_sign_algo(&der, &PKCS_ML_DSA_65)
            .map_err(|error| IdentityError::Key(error.to_string()))
    }

    pub(crate) fn tls(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.0.clone()))
    }
}

impl fmt::Debug for PrivateKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PrivateKey(..)")
    }
}

/// Subject, validity and serial number, shared by the authority and every certificate it issues.
fn certificate_params(common_name: &str) -> Result<CertificateParams, IdentityError> {
    let epoch = rcgen::date_time_ymd(1970, 1, 1);
    let start = unix_now()?.saturating_sub(DAY);
    let not_before = epoch
        .checked_add(start.try_into().map_err(|_| IdentityError::Clock)?)
        .ok_or(IdentityError::Clock)?;
    let not_after = not_before
        .checked_add(VALIDITY.try_into().map_err(|_| IdentityError::Clock)?)
        .ok_or(IdentityError::Clock)?;

    // A positive 16-byte serial whose first byte is never zero, so it encodes at full length.
    let mut serial = random::<16>()?;
    serial[0] = (serial[0] & 0x7f) | 0x40;

    let mut params = CertificateParams::default();
    params.distinguished_name = DistinguishedName::new();
    params
        .distinguished_name
        .push(DnType::CommonName, common_name);
    params.not_before = not_before;
    params.not_after = not_after;
    params.serial_number = Some(SerialNumber::from_slice(&serial));
    Ok(params)
}

/// The authority's own certificate settings: a certificate authority that may sign only leaves.
/// `issue` rebuilds these to name the issuer; only the name and key usages are read there.
fn authority_params() -> Result<CertificateParams, IdentityError> {
    let mut params = certificate_params(AUTHORITY_NAME)?;
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    Ok(params)
}

/// The mainframe's certificate authority: its certificate and its private key. It is stored in
/// the replicated state, so every machine can issue certificates.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Authority {
    pub(crate) certificate: AuthorityCertificate,
    pub(crate) key: PrivateKey,
}

impl Authority {
    /// Makes a new authority with a fresh key and a self-signed certificate.
    ///
    /// # Errors
    ///
    /// Fails if the random number generator, the clock or certificate signing fails.
    pub fn create() -> Result<Authority, IdentityError> {
        let key = PrivateKey::generate()?;
        let certificate = authority_params()?.self_signed(&key.key_pair()?)?;
        Ok(Authority {
            certificate: AuthorityCertificate(certificate.der().to_vec()),
            key,
        })
    }

    /// Puts an authority back together from a certificate and a private key that arrived apart,
    /// checking what [`Authority::create`] guarantees by construction: the key is the private
    /// half of the public key the certificate holds.
    ///
    /// Fails with [`IdentityError::Key`] for a key that is not an ML-DSA-65 PKCS#8 key,
    /// [`IdentityError::Certificate`] for a certificate that does not parse, and
    /// [`IdentityError::WrongKey`] when the certificate holds another public key.
    pub(crate) fn from_parts(
        certificate: AuthorityCertificate,
        key: PrivateKey,
    ) -> Result<Authority, IdentityError> {
        let public_key = key.key_pair()?.subject_public_key_info();
        let (_, parsed) = x509_parser::parse_x509_certificate(&certificate.0)
            .map_err(|error| IdentityError::Certificate(error.to_string()))?;
        if parsed.public_key().raw != public_key {
            return Err(IdentityError::WrongKey);
        }

        Ok(Authority { certificate, key })
    }

    #[must_use]
    pub fn certificate(&self) -> &AuthorityCertificate {
        &self.certificate
    }

    /// Issues a certificate for `key` in `role`. Everything in the certificate is set here; the
    /// key is the only thing taken from the caller.
    ///
    /// # Errors
    ///
    /// Fails for an operator name that is not 1 to 64 ASCII letters, digits, `-` or `_`, or if
    /// the stored key, the clock or certificate signing fails.
    pub fn issue(&self, key: &PublicKey, role: &Role) -> Result<IssuedCertificate, IdentityError> {
        if let Role::Operator { name } = role
            && !is_operator_name(name)
        {
            return Err(IdentityError::OperatorName(name.clone()));
        }

        let uri = role.uri();
        let mut params = certificate_params(&uri)?;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.use_authority_key_identifier_extension = true;
        match role {
            Role::Machine { .. } => {
                params.subject_alt_names = vec![
                    SanType::DnsName(SERVER_NAME.try_into()?),
                    SanType::URI(uri.try_into()?),
                ];
                params.extended_key_usages = vec![
                    ExtendedKeyUsagePurpose::ServerAuth,
                    ExtendedKeyUsagePurpose::ClientAuth,
                ];
            }

            Role::Operator { .. } => {
                params.subject_alt_names = vec![SanType::URI(uri.try_into()?)];
                params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
            }
        }

        let issuer = Issuer::new(authority_params()?, self.key.key_pair()?);
        let certificate = params.signed_by(&BareKey(key), &issuer)?;
        Ok(IssuedCertificate(certificate.der().to_vec()))
    }
}

/// A freshly generated private key waiting for its certificate. It is serialized as the private
/// key alone, so the operator tool can save it before it calls the mainframe.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "PrivateKey", into = "PrivateKey")]
pub struct PendingIdentity {
    key: PrivateKey,
    public_key: PublicKey,
}

impl PendingIdentity {
    /// Generates a new ML-DSA-65 key.
    ///
    /// # Errors
    ///
    /// Fails if key generation fails.
    pub fn generate() -> Result<PendingIdentity, IdentityError> {
        PendingIdentity::try_from(PrivateKey::generate()?)
    }

    #[must_use]
    pub fn public_key(&self) -> PublicKey {
        self.public_key.clone()
    }

    /// Joins this key with the certificate the mainframe issued for it. `expected` is the
    /// fingerprint from the join address; it ties the answer to that address and to this key,
    /// so a wrong answer fails here and not later in a handshake.
    ///
    /// # Errors
    ///
    /// Fails unless `authority` has the `expected` fingerprint, `issued` verifies against
    /// `authority` (for a machine also as a server named [`SERVER_NAME`]), `issued` holds this
    /// identity's public key, and `issued` names a role.
    pub fn complete(
        self,
        issued: IssuedCertificate,
        authority: AuthorityCertificate,
        expected: &AuthorityFingerprint,
    ) -> Result<Identity, IdentityError> {
        if authority.fingerprint() != *expected {
            return Err(IdentityError::FingerprintMismatch);
        }

        let leaf = issued.der();
        let now = UnixTime::now();
        WebPkiClientVerifier::builder_with_provider(tls::roots(authority.der())?, tls::provider())
            .build()?
            .verify_client_cert(&leaf, &[], now)
            .map_err(IdentityError::NotIssuedByAuthority)?;

        let (_, parsed) = x509_parser::parse_x509_certificate(&issued.0)
            .map_err(|error| IdentityError::Certificate(error.to_string()))?;
        if parsed.public_key().raw != BareKey(&self.public_key).subject_public_key_info() {
            return Err(IdentityError::WrongKey);
        }

        let role = peer_role(std::slice::from_ref(&leaf)).ok_or(IdentityError::NoRole)?;
        if let Role::Machine { .. } = role {
            ServerVerifier::trusting(&authority)
                .verify(&leaf, &[], now)
                .map_err(IdentityError::NotIssuedByAuthority)?;
        }

        Ok(Identity {
            key: self.key,
            certificate: issued,
            authority,
            role,
        })
    }
}

impl TryFrom<PrivateKey> for PendingIdentity {
    type Error = IdentityError;

    fn try_from(key: PrivateKey) -> Result<Self, Self::Error> {
        let public_key = key
            .key_pair()?
            .public_key_raw()
            .try_into()
            .map_err(|_| IdentityError::Key("not an ML-DSA-65 key".to_owned()))?;
        Ok(PendingIdentity {
            key,
            public_key: PublicKey(public_key),
        })
    }
}

impl From<PendingIdentity> for PrivateKey {
    fn from(pending: PendingIdentity) -> Self {
        pending.key
    }
}

/// A private key, its certificate and the authority's certificate. Reading one back from its
/// serialized form runs the same checks as [`PendingIdentity::complete`].
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "StoredIdentity", into = "StoredIdentity")]
pub struct Identity {
    pub(crate) key: PrivateKey,
    pub(crate) certificate: IssuedCertificate,
    pub(crate) authority: AuthorityCertificate,
    role: Role,
}

impl Identity {
    /// The role named in this identity's certificate.
    #[must_use]
    pub fn role(&self) -> &Role {
        &self.role
    }

    #[must_use]
    pub fn authority(&self) -> &AuthorityCertificate {
        &self.authority
    }
}

/// The serialized form of an [`Identity`]; the role is read back from the certificate.
#[derive(Serialize, Deserialize)]
struct StoredIdentity {
    key: PrivateKey,
    certificate: IssuedCertificate,
    authority: AuthorityCertificate,
}

impl TryFrom<StoredIdentity> for Identity {
    type Error = IdentityError;

    fn try_from(stored: StoredIdentity) -> Result<Self, Self::Error> {
        let expected = stored.authority.fingerprint();
        PendingIdentity::try_from(stored.key)?.complete(
            stored.certificate,
            stored.authority,
            &expected,
        )
    }
}

impl From<Identity> for StoredIdentity {
    fn from(identity: Identity) -> Self {
        StoredIdentity {
            key: identity.key,
            certificate: identity.certificate,
            authority: identity.authority,
        }
    }
}

/// Reads the role of the peer on a connection from the first URI name of its first certificate.
/// It does not verify the chain; the TLS handshake already did. Returns `None` for an empty
/// slice, an unreadable certificate, or a URI that names no machine or operator.
#[must_use]
pub fn peer_role(peer_certificates: &[CertificateDer<'_>]) -> Option<Role> {
    let first = peer_certificates.first()?;
    let (_, certificate) = x509_parser::parse_x509_certificate(first.as_ref()).ok()?;
    let names = certificate.subject_alternative_name().ok()??;
    let uri = names
        .value
        .general_names
        .iter()
        .find_map(|name| match name {
            GeneralName::URI(uri) => Some(*uri),
            _ => None,
        })?;
    Role::from_uri(uri)
}

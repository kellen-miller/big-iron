//! The identity types to and from the messages of `proto/bigiron/v1/identity.proto`. `From`
//! builds a message; `TryFrom` reads one back and checks only that its bytes can be the type:
//! exact lengths, a certificate that parses, a private key that parses and belongs to the
//! authority's certificate. No policy is applied, and every value converts back unchanged.
//!
//! The generated messages print their bytes in full with `{:?}`, so nothing here formats a
//! message, and [`WireError`] names a field without holding any of its bytes. The private key's
//! bytes leave this crate only inside the `Authority` message.

use big_iron_proto::generated::bigiron::v1 as proto;

use crate::certificate::PrivateKey;
use crate::join::CODE_BITS;
use crate::{
    Authority, AuthorityCertificate, AuthorityFingerprint, IdentityError, IssuedCertificate,
    JoinCode, KeyDigest, PublicKey,
};

/// A join code's 100 bits fill 12 bytes and the high 4 bits of a 13th.
const CODE_BYTES: usize = 13;
/// The low 4 bits of the last byte of a packed join code, which are always zero.
const CODE_UNUSED_BITS: u8 = 0x0f;

/// A message that does not convert to the type it stands for: which field, and why. `Fault` is
/// the reasons the crate converting it has, which never hold the field's bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("protobuf field {field} {fault}")]
pub struct FieldError<Fault> {
    /// The field, written `Message.field`.
    pub field: &'static str,
    pub fault: Fault,
}

/// A message that does not convert to the identity type it stands for: which field, and why.
pub type WireError = FieldError<WireFault>;

/// Why a field of an identity message does not convert. It never holds the field's bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum WireFault {
    #[error("is missing")]
    Missing,
    #[error("is {actual} bytes, not {expected}")]
    Length { expected: usize, actual: usize },
    #[error("is not one X.509 certificate in DER")]
    NotCertificate,
    #[error("is not an ML-DSA-65 private key in PKCS#8 form")]
    NotKey,
    #[error("is not the private key of the public key the certificate holds")]
    NotCertificatesKey,
    #[error("has a bit set after the join code's 100 bits")]
    UnusedBits,
}

/// Bytes that must be exactly `N` long.
fn exact<const N: usize>(field: &'static str, bytes: Vec<u8>) -> Result<[u8; N], WireError> {
    let actual = bytes.len();
    <[u8; N]>::try_from(bytes).map_err(|_| WireError {
        field,
        fault: WireFault::Length {
            expected: N,
            actual,
        },
    })
}

/// Bytes that must be exactly one X.509 certificate in DER, with nothing after it.
fn certificate_der(field: &'static str, der: Vec<u8>) -> Result<Vec<u8>, WireError> {
    match x509_parser::parse_x509_certificate(&der) {
        Ok(([], _)) => Ok(der),
        _ => Err(WireError {
            field,
            fault: WireFault::NotCertificate,
        }),
    }
}

impl From<AuthorityCertificate> for proto::AuthorityCertificate {
    fn from(certificate: AuthorityCertificate) -> Self {
        proto::AuthorityCertificate {
            der: certificate.0,
            ..Default::default()
        }
    }
}

impl TryFrom<proto::AuthorityCertificate> for AuthorityCertificate {
    type Error = WireError;

    fn try_from(message: proto::AuthorityCertificate) -> Result<Self, Self::Error> {
        certificate_der("AuthorityCertificate.der", message.der).map(AuthorityCertificate)
    }
}

impl From<AuthorityFingerprint> for proto::AuthorityFingerprint {
    fn from(fingerprint: AuthorityFingerprint) -> Self {
        proto::AuthorityFingerprint {
            sha256: fingerprint.0.to_vec(),
            ..Default::default()
        }
    }
}

impl TryFrom<proto::AuthorityFingerprint> for AuthorityFingerprint {
    type Error = WireError;

    fn try_from(message: proto::AuthorityFingerprint) -> Result<Self, Self::Error> {
        exact("AuthorityFingerprint.sha256", message.sha256).map(AuthorityFingerprint)
    }
}

impl From<PublicKey> for proto::PublicKey {
    fn from(key: PublicKey) -> Self {
        proto::PublicKey {
            raw: key.0.to_vec(),
            ..Default::default()
        }
    }
}

impl TryFrom<proto::PublicKey> for PublicKey {
    type Error = WireError;

    fn try_from(message: proto::PublicKey) -> Result<Self, Self::Error> {
        exact("PublicKey.raw", message.raw).map(PublicKey)
    }
}

impl From<KeyDigest> for proto::KeyDigest {
    fn from(digest: KeyDigest) -> Self {
        proto::KeyDigest {
            sha256: digest.0.to_vec(),
            ..Default::default()
        }
    }
}

impl TryFrom<proto::KeyDigest> for KeyDigest {
    type Error = WireError;

    fn try_from(message: proto::KeyDigest) -> Result<Self, Self::Error> {
        exact("KeyDigest.sha256", message.sha256).map(KeyDigest)
    }
}

impl From<IssuedCertificate> for proto::IssuedCertificate {
    fn from(certificate: IssuedCertificate) -> Self {
        proto::IssuedCertificate {
            der: certificate.0,
            ..Default::default()
        }
    }
}

impl TryFrom<proto::IssuedCertificate> for IssuedCertificate {
    type Error = WireError;

    fn try_from(message: proto::IssuedCertificate) -> Result<Self, Self::Error> {
        certificate_der("IssuedCertificate.der", message.der).map(IssuedCertificate)
    }
}

impl From<Authority> for proto::Authority {
    fn from(authority: Authority) -> Self {
        proto::Authority {
            certificate: proto::AuthorityCertificate::from(authority.certificate).into(),
            private_key: authority.key.0,
            ..Default::default()
        }
    }
}

/// Checked: the private key must parse and must belong to the certificate.
impl TryFrom<proto::Authority> for Authority {
    type Error = WireError;

    fn try_from(message: proto::Authority) -> Result<Self, Self::Error> {
        let certificate = message.certificate.into_option().ok_or(WireError {
            field: "Authority.certificate",
            fault: WireFault::Missing,
        })?;
        let certificate = AuthorityCertificate::try_from(certificate)?;
        Authority::from_parts(certificate, PrivateKey(message.private_key)).map_err(|error| {
            // The certificate parsed above, so any other failure is the key's own.
            let fault = match error {
                IdentityError::WrongKey => WireFault::NotCertificatesKey,
                _ => WireFault::NotKey,
            };
            WireError {
                field: "Authority.private_key",
                fault,
            }
        })
    }
}

/// The code's 100 bits first, as they stand in the key's digest.
impl From<JoinCode> for proto::JoinCode {
    fn from(code: JoinCode) -> Self {
        let leading = (code.0 << (128 - CODE_BITS)).to_be_bytes();
        proto::JoinCode {
            value: leading[..CODE_BYTES].to_vec(),
            ..Default::default()
        }
    }
}

impl TryFrom<proto::JoinCode> for JoinCode {
    type Error = WireError;

    fn try_from(message: proto::JoinCode) -> Result<Self, Self::Error> {
        let field = "JoinCode.value";
        let packed: [u8; CODE_BYTES] = exact(field, message.value)?;
        if packed[CODE_BYTES - 1] & CODE_UNUSED_BITS != 0 {
            return Err(WireError {
                field,
                fault: WireFault::UnusedBits,
            });
        }

        let mut leading = [0; 16];
        leading[..CODE_BYTES].copy_from_slice(&packed);
        Ok(JoinCode(u128::from_be_bytes(leading) >> (128 - CODE_BITS)))
    }
}

//! Certificates, roles and enrollment strings. This crate hides all cryptography: callers never
//! see the certificate libraries, and no other crate builds a TLS setting. It creates a mainframe
//! authority, issues a certificate for a public key and a role, builds the TLS settings for a
//! server or client, tells the role of the peer on a connection, and encodes and decodes an
//! enrollment string.
//!
//! Everything is post-quantum and nothing is configurable: ML-DSA-65 keys and signatures (the
//! only signature accepted), TLS 1.3 with the single key exchange group `X25519MLKEM768`, the
//! cipher suites AES-256-GCM and ChaCha20-Poly1305, SHA-256 and 32-byte secrets.

use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_lc_rs::{digest, rand};

mod certificate;
mod enrollment;
mod tls;

pub use certificate::{
    Authority, AuthorityCertificate, AuthorityFingerprint, Identity, IssuedCertificate, KeyDigest,
    PendingIdentity, PublicKey, Role, peer_role,
};
pub use enrollment::{Enrollment, EnrollmentId, EnrollmentKind, EnrollmentSecret, SecretDigest};
pub use tls::enrollment_tls;

/// The name every machine certificate carries and every client checks, whatever address it dials.
pub const SERVER_NAME: &str = "machine.big-iron.internal";

/// The port every machine serves the mainframe on.
pub const MAINFRAME_PORT: u16 = 7443;

/// Why an identity operation failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum IdentityError {
    #[error("the system random number generator failed")]
    Random,
    #[error("the system clock is outside the range certificates can express")]
    Clock,
    #[error("certificate: {0}")]
    Certificate(String),
    #[error("private key: {0}")]
    Key(String),
    #[error("operator name must be 1 to 64 ASCII letters, digits, '-' or '_', got {0:?}")]
    OperatorName(String),
    #[error("the authority certificate does not have the fingerprint from the enrollment string")]
    FingerprintMismatch,
    #[error("the issued certificate does not verify against the authority: {0}")]
    NotIssuedByAuthority(rustls::Error),
    #[error("the issued certificate holds a different public key")]
    WrongKey,
    #[error("the issued certificate names no machine or operator")]
    NoRole,
    #[error("TLS settings: {0}")]
    Tls(#[from] rustls::Error),
    #[error("TLS certificate verifier: {0}")]
    Verifier(#[from] rustls::server::VerifierBuilderError),
    #[error("enrollment string: {0}")]
    Enrollment(&'static str),
}

impl From<rcgen::Error> for IdentityError {
    fn from(error: rcgen::Error) -> Self {
        Self::Certificate(error.to_string())
    }
}

/// SHA-256, the only hash this crate uses.
fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut out = [0; 32];
    out.copy_from_slice(digest::digest(&digest::SHA256, bytes).as_ref());
    out
}

/// Bytes from the system's secure random number generator.
fn random<const N: usize>() -> Result<[u8; N], IdentityError> {
    let mut bytes = [0; N];
    rand::fill(&mut bytes).map_err(|_| IdentityError::Random)?;
    Ok(bytes)
}

/// The time since the Unix epoch.
fn unix_now() -> Result<Duration, IdentityError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| IdentityError::Clock)
}

/// How fingerprints, digests and ids are shown to people: lowercase hex.
fn write_hex(f: &mut fmt::Formatter<'_>, bytes: &[u8]) -> fmt::Result {
    for byte in bytes {
        write!(f, "{byte:02x}")?;
    }

    Ok(())
}

/// How every byte value in this crate is serialized: one URL-safe base64 string without padding.
/// Deserializing fails for text that is not base64 or decodes to the wrong number of bytes.
mod base64url {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use serde::de::Error as _;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(crate) fn serialize<S: Serializer>(
        bytes: &impl AsRef<[u8]>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&URL_SAFE_NO_PAD.encode(bytes))
    }

    pub(crate) fn deserialize<'de, D, T>(deserializer: D) -> Result<T, D::Error>
    where
        D: Deserializer<'de>,
        T: TryFrom<Vec<u8>>,
    {
        let text = String::deserialize(deserializer)?;
        let bytes = URL_SAFE_NO_PAD
            .decode(text.as_bytes())
            .map_err(D::Error::custom)?;
        let length = bytes.len();
        T::try_from(bytes).map_err(|_| D::Error::invalid_length(length, &"the expected length"))
    }
}

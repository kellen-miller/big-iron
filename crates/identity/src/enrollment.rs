//! Enrollment strings: the one-time code a new machine or operator uses to join.

use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

use crate::{AuthorityFingerprint, IdentityError, random, sha256, unix_now, write_hex};

/// The first byte of every encoded enrollment.
const VERSION: u8 = 1;
/// The most addresses one enrollment string carries.
const MOST_ENDPOINTS: usize = 8;
/// Version, id, secret, kind, fingerprint, expiry and endpoint count.
const FIXED_BYTES: usize = 1 + 8 + 32 + 1 + 32 + 8 + 1;
/// Family, IPv6 address and port.
const LARGEST_ENDPOINT: usize = 1 + 16 + 2;
const LONGEST_TEXT: usize = (FIXED_BYTES + MOST_ENDPOINTS * LARGEST_ENDPOINT).div_ceil(3) * 4;
const IPV4: u8 = 4;
const IPV6: u8 = 6;

/// Whether an enrollment admits a machine or an operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EnrollmentKind {
    Machine,
    Operator,
}

/// Names an enrollment in the replicated state: 8 random bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EnrollmentId(#[serde(with = "crate::base64url")] [u8; 8]);

impl fmt::Display for EnrollmentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(f, &self.0)
    }
}

/// The one-time secret of an enrollment: 32 random bytes. Only its digest is stored. Its
/// `Debug` output never includes the bytes, and comparing two takes constant time.
#[derive(Clone)]
pub struct EnrollmentSecret([u8; 32]);

impl fmt::Debug for EnrollmentSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EnrollmentSecret(..)")
    }
}

impl PartialEq for EnrollmentSecret {
    fn eq(&self, other: &Self) -> bool {
        self.0.ct_eq(&other.0).into()
    }
}

impl Eq for EnrollmentSecret {}

/// The SHA-256 of an enrollment secret, which the replicated state keeps instead of the secret.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SecretDigest(#[serde(with = "crate::base64url")] [u8; 32]);

impl SecretDigest {
    /// Tells, in constant time, whether `secret` is the one this digest was made from.
    #[must_use]
    pub fn matches(&self, secret: &EnrollmentSecret) -> bool {
        self.0.ct_eq(&sha256(&secret.0)).into()
    }
}

/// A one-time secret, the authority's fingerprint and addresses to contact. It travels as one
/// line of text: see the `Display` and `FromStr` implementations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Enrollment {
    pub id: EnrollmentId,
    pub secret: EnrollmentSecret,
    pub kind: EnrollmentKind,
    pub authority: AuthorityFingerprint,
    pub endpoints: Vec<SocketAddr>,
    /// Seconds since the Unix epoch.
    pub expires_at: u64,
}

impl Enrollment {
    /// Makes an enrollment with a fresh id and secret that expires `lifetime` from now.
    ///
    /// # Errors
    ///
    /// Fails for more than 8 endpoints, or if the random number generator or the clock fails.
    pub fn create(
        kind: EnrollmentKind,
        authority: AuthorityFingerprint,
        endpoints: Vec<SocketAddr>,
        lifetime: Duration,
    ) -> Result<Enrollment, IdentityError> {
        if endpoints.len() > MOST_ENDPOINTS {
            return Err(IdentityError::Enrollment("more than 8 endpoints"));
        }

        Ok(Enrollment {
            id: EnrollmentId(random()?),
            secret: EnrollmentSecret(random()?),
            kind,
            authority,
            endpoints,
            expires_at: unix_now()?.saturating_add(lifetime).as_secs(),
        })
    }

    #[must_use]
    pub fn secret_digest(&self) -> SecretDigest {
        SecretDigest(sha256(&self.secret.0))
    }
}

/// One line of URL-safe base64 without padding. The decoded bytes are: the format version (1),
/// the id, the secret, the kind (0 machine, 1 operator), the fingerprint, the expiry as a
/// big-endian `u64`, the number of endpoints, and per endpoint its family (4 or 6), address and
/// big-endian port. Only the first 8 endpoints are written, and an IPv6 endpoint loses its flow
/// label and scope id.
impl fmt::Display for Enrollment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let endpoints = &self.endpoints[..self.endpoints.len().min(MOST_ENDPOINTS)];
        let mut bytes = Vec::with_capacity(FIXED_BYTES + endpoints.len() * LARGEST_ENDPOINT);
        bytes.push(VERSION);
        bytes.extend_from_slice(&self.id.0);
        bytes.extend_from_slice(&self.secret.0);
        bytes.push(match self.kind {
            EnrollmentKind::Machine => 0,
            EnrollmentKind::Operator => 1,
        });
        bytes.extend_from_slice(&self.authority.0);
        bytes.extend_from_slice(&self.expires_at.to_be_bytes());
        bytes.push(u8::try_from(endpoints.len()).map_err(|_| fmt::Error)?);
        for endpoint in endpoints {
            match endpoint.ip() {
                IpAddr::V4(ip) => {
                    bytes.push(IPV4);
                    bytes.extend_from_slice(&ip.octets());
                }

                IpAddr::V6(ip) => {
                    bytes.push(IPV6);
                    bytes.extend_from_slice(&ip.octets());
                }
            }

            bytes.extend_from_slice(&endpoint.port().to_be_bytes());
        }

        f.write_str(&URL_SAFE_NO_PAD.encode(bytes))
    }
}

/// Reads the text `Display` writes. Rejects other versions, truncated or oversized input, and
/// trailing bytes.
impl FromStr for Enrollment {
    type Err = IdentityError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.len() > LONGEST_TEXT {
            return Err(IdentityError::Enrollment("too long"));
        }

        let bytes = URL_SAFE_NO_PAD
            .decode(text)
            .map_err(|_| IdentityError::Enrollment("not URL-safe base64"))?;
        let mut input = bytes.as_slice();
        let [version] = take(&mut input)?;
        if version != VERSION {
            return Err(IdentityError::Enrollment("unknown format version"));
        }

        let id = EnrollmentId(take(&mut input)?);
        let secret = EnrollmentSecret(take(&mut input)?);
        let kind = match take(&mut input)? {
            [0] => EnrollmentKind::Machine,
            [1] => EnrollmentKind::Operator,
            _ => return Err(IdentityError::Enrollment("unknown kind")),
        };
        let authority = AuthorityFingerprint(take(&mut input)?);
        let expires_at = u64::from_be_bytes(take(&mut input)?);
        let [count] = take(&mut input)?;
        if usize::from(count) > MOST_ENDPOINTS {
            return Err(IdentityError::Enrollment("more than 8 endpoints"));
        }

        let mut endpoints = Vec::with_capacity(usize::from(count));
        for _ in 0..count {
            let ip = match take(&mut input)? {
                [IPV4] => IpAddr::from(take::<4>(&mut input)?),
                [IPV6] => IpAddr::from(take::<16>(&mut input)?),
                _ => return Err(IdentityError::Enrollment("unknown address family")),
            };
            endpoints.push(SocketAddr::new(ip, u16::from_be_bytes(take(&mut input)?)));
        }

        if !input.is_empty() {
            return Err(IdentityError::Enrollment("trailing bytes"));
        }

        Ok(Enrollment {
            id,
            secret,
            kind,
            authority,
            endpoints,
            expires_at,
        })
    }
}

/// Takes the next `N` bytes off the front of `input`.
fn take<const N: usize>(input: &mut &[u8]) -> Result<[u8; N], IdentityError> {
    let (head, rest) = input
        .split_first_chunk::<N>()
        .ok_or(IdentityError::Enrollment("truncated"))?;
    *input = rest;
    Ok(*head)
}

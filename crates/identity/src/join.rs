//! The public values a joiner needs: the join address it dials and the join code an operator
//! commissions. Neither is a secret.

use std::fmt;
use std::net::SocketAddr;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{AuthorityFingerprint, IdentityError, KeyDigest, deserialize_text};

/// The most endpoints one join address lists.
const MOST_ENDPOINTS: usize = 8;
/// A join code holds 100 bits, 5 to a symbol.
const CODE_SYMBOLS: usize = 20;
pub(crate) const CODE_BITS: u32 = 100;
/// Crockford's base32 alphabet: no `I`, `L`, `O` or `U`.
const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Where a joiner finds the mainframe and how it recognizes it: the authority's fingerprint and
/// the addresses of one or more machines. Its text form is
/// `<64 lowercase hex digits>@<ip:port>[,<ip:port>...]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JoinAddress {
    pub authority: AuthorityFingerprint,
    pub endpoints: Vec<SocketAddr>,
}

/// Writes every endpoint, even more than [`FromStr`] reads back.
impl fmt::Display for JoinAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@", self.authority)?;
        for (index, endpoint) in self.endpoints.iter().enumerate() {
            if index > 0 {
                f.write_str(",")?;
            }

            write!(f, "{endpoint}")?;
        }

        Ok(())
    }
}

/// Reads the text `Display` writes. The fingerprint may be in either case. Rejects whitespace
/// anywhere, a missing `@`, no endpoint, more than 8 endpoints and an endpoint that is not
/// `ip:port`.
impl FromStr for JoinAddress {
    type Err = IdentityError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let malformed = |why| IdentityError::Malformed {
            what: "join address",
            why,
        };
        if text.chars().any(char::is_whitespace) {
            return Err(malformed("contains whitespace"));
        }

        let (authority, endpoints) = text.split_once('@').ok_or(malformed(
            "has no '@' between the fingerprint and the endpoints",
        ))?;
        let authority = authority.parse()?;
        if endpoints.is_empty() {
            return Err(malformed("has no endpoint"));
        }

        if endpoints.split(',').count() > MOST_ENDPOINTS {
            return Err(malformed("has more than 8 endpoints"));
        }

        let endpoints = endpoints
            .split(',')
            .map(|endpoint| {
                endpoint
                    .parse()
                    .map_err(|_| malformed("has an endpoint that is not ip:port"))
            })
            .collect::<Result<_, _>>()?;
        Ok(JoinAddress {
            authority,
            endpoints,
        })
    }
}

/// The first 100 bits of a key's fingerprint. A joining machine shows it on its console and an
/// operator types it to commission the machine. Its one text form, also in JSON, is 20 symbols of
/// Crockford base32 in upper case, in groups of four joined by `-`: `K7QF-2M9X-PTRA-4WZC-81DN`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct JoinCode(pub(crate) u128);

impl KeyDigest {
    /// This key's join code: the first 12 bytes of the digest and the high 4 bits of the 13th.
    #[must_use]
    pub fn code(&self) -> JoinCode {
        let mut leading = [0; 16];
        leading[..13].copy_from_slice(&self.0[..13]);
        JoinCode(u128::from_be_bytes(leading) >> (128 - CODE_BITS))
    }
}

/// The first symbol holds the top 5 bits.
impl fmt::Display for JoinCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for index in 0..CODE_SYMBOLS {
            if index > 0 && index % 4 == 0 {
                f.write_str("-")?;
            }

            let shift = 5 * (CODE_SYMBOLS - 1 - index);
            let digit = u8::try_from((self.0 >> shift) & 0x1f).map_err(|_| fmt::Error)?;
            write!(f, "{}", char::from(CROCKFORD[usize::from(digit)]))?;
        }

        Ok(())
    }
}

/// Reads a code as a person types it: in either case, ignoring `-`, and reading `O` as `0` and
/// `I` or `L` as `1`. Rejects any other character and any number of symbols but 20.
impl FromStr for JoinCode {
    type Err = IdentityError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let malformed = |why| IdentityError::Malformed {
            what: "join code",
            why,
        };
        let mut value: u128 = 0;
        let mut symbols = 0;
        for character in text.chars().filter(|character| *character != '-') {
            let symbol = match character.to_ascii_uppercase() {
                'O' => '0',
                'I' | 'L' => '1',
                other => other,
            };
            let (digit, _) = (0_u8..)
                .zip(CROCKFORD)
                .find(|(_, candidate)| char::from(**candidate) == symbol)
                .ok_or(malformed(
                    "contains a character that is not Crockford base32",
                ))?;
            symbols += 1;
            if symbols > CODE_SYMBOLS {
                return Err(malformed("is longer than 20 symbols"));
            }

            value = (value << 5) | u128::from(digit);
        }

        if symbols != CODE_SYMBOLS {
            return Err(malformed("is shorter than 20 symbols"));
        }

        Ok(JoinCode(value))
    }
}

impl Serialize for JoinCode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for JoinCode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserialize_text(deserializer)
    }
}

//! An app as the replicated state knows it: its name and the WebAssembly component it runs.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};

const LONGEST_APP_NAME: usize = 63;

/// An app's name: 1 to 63 lowercase ASCII letters, digits and `-`, starting with a letter. It is
/// checked when it is built and when it is read from JSON, so every `AppName` follows the rule.
/// Names sort in byte order, which is the order the placement policy takes apps in.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AppName(String);

impl AppName {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for AppName {
    type Error = InvalidAppName;

    fn try_from(name: String) -> Result<AppName, InvalidAppName> {
        let valid = (1..=LONGEST_APP_NAME).contains(&name.len())
            && name.starts_with(|first: char| first.is_ascii_lowercase())
            && name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
        if valid {
            Ok(AppName(name))
        } else {
            Err(InvalidAppName)
        }
    }
}

impl FromStr for AppName {
    type Err = InvalidAppName;

    fn from_str(name: &str) -> Result<AppName, InvalidAppName> {
        AppName::try_from(name.to_owned())
    }
}

impl From<AppName> for String {
    fn from(name: AppName) -> String {
        name.0
    }
}

impl fmt::Display for AppName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A name outside the rule for [`AppName`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidAppName;

impl fmt::Display for InvalidAppName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "an app name must be 1 to 63 lowercase ASCII letters, digits or '-', starting with a \
             letter",
        )
    }
}

impl std::error::Error for InvalidAppName {}

/// An app's WebAssembly component and its SHA-256 digest. The bytes are shared: a clone points at
/// the same bytes, so publishing a new copy of the state does not copy any component. The digest
/// is computed once, when the component is built or read from JSON. In JSON it is base64 text.
#[derive(Clone, PartialEq, Eq)]
pub struct Component {
    bytes: Arc<[u8]>,
    digest: [u8; 32],
}

impl Component {
    #[must_use]
    pub fn new(bytes: Vec<u8>) -> Component {
        let digest = Sha256::digest(&bytes).into();
        Component {
            bytes: Arc::from(bytes),
            digest,
        }
    }

    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    #[must_use]
    pub fn digest(&self) -> &[u8; 32] {
        &self.digest
    }

    /// The digest as 64 lowercase hex digits.
    #[must_use]
    pub fn digest_hex(&self) -> String {
        digest_to_hex(&self.digest)
    }
}

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// A component's digest as 64 lowercase hex digits, the form the status shows.
pub(crate) fn digest_to_hex(digest: &[u8; 32]) -> String {
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
        hex.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
    }

    hex
}

/// Reads back exactly what [`digest_to_hex`] writes; `None` for any other text, upper case
/// included.
pub(crate) fn digest_from_hex(text: &str) -> Option<[u8; 32]> {
    let digit = |symbol: u8| HEX_DIGITS.iter().position(|known| *known == symbol);
    let (pairs, []) = text.as_bytes().as_chunks::<2>() else {
        return None;
    };
    if pairs.len() != 32 {
        return None;
    }

    let mut digest = [0; 32];
    for (byte, [high, low]) in digest.iter_mut().zip(pairs) {
        *byte = u8::try_from(digit(*high)? * 16 + digit(*low)?).ok()?;
    }

    Some(digest)
}

/// The length and digest only: a component can be megabytes.
impl fmt::Debug for Component {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Component")
            .field("len", &self.bytes.len())
            .field("digest", &self.digest_hex())
            .finish()
    }
}

impl Serialize for Component {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(&self.bytes))
    }
}

impl<'de> Deserialize<'de> for Component {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Component, D::Error> {
        let text = String::deserialize(deserializer)?;
        let bytes = STANDARD
            .decode(text)
            .map_err(<D::Error as serde::de::Error>::custom)?;
        Ok(Component::new(bytes))
    }
}

#[cfg(test)]
mod tests;

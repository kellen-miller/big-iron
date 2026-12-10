//! The operator file: one TOML file holding the operator's name and either the key that waits for
//! its certificate or the complete identity with the endpoints it reaches the mainframe at. It is
//! readable only by its owner on Unix, and replaced whole, so a failed write leaves the old one.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write as _};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use big_iron_identity::{AuthorityFingerprint, Identity, PendingIdentity};
use serde::{Deserialize, Serialize};

use crate::OperatorError;

/// What the operator file holds, by stage: `stage = "waiting"` after `bi init`, and
/// `stage = "connected"` once `bi connect` has collected the certificate.
#[derive(Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "lowercase")]
pub(crate) enum OperatorFile {
    Waiting {
        name: String,
        /// Boxed: the public key in it is almost 2 KiB.
        key: Box<PendingIdentity>,
    },
    Connected {
        name: String,
        /// The mainframe's authority, for a person to read; it must match the identity's.
        authority: AuthorityFingerprint,
        endpoints: Vec<SocketAddr>,
        identity: Identity,
    },
}

impl OperatorFile {
    /// The file of a connected operator.
    pub(crate) fn connected(
        name: String,
        endpoints: Vec<SocketAddr>,
        identity: Identity,
    ) -> OperatorFile {
        OperatorFile::Connected {
            name,
            authority: identity.authority().fingerprint(),
            endpoints,
            identity,
        }
    }

    /// Reads the file at `path`; `None` when there is none.
    pub(crate) fn read(path: &Path) -> Result<Option<OperatorFile>, OperatorError> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(OperatorError::File {
                    action: "read",
                    path: path.to_owned(),
                    source,
                });
            }
        };
        let unreadable = |reason| OperatorError::Unreadable {
            path: path.to_owned(),
            reason,
        };
        let file: OperatorFile =
            toml::from_str(&text).map_err(|error| unreadable(error.message().to_owned()))?;
        if let OperatorFile::Connected {
            authority,
            identity,
            ..
        } = &file
            && *authority != identity.authority().fingerprint()
        {
            return Err(unreadable(
                "its authority does not match its identity's".to_owned(),
            ));
        }

        Ok(Some(file))
    }

    /// Writes the whole file to a new file beside `path`, created with mode `0600` on Unix, and
    /// renames it over `path`. Creates the parent directory when it is missing.
    pub(crate) fn write(&self, path: &Path) -> Result<(), OperatorError> {
        let failed = |action, source| OperatorError::File {
            action,
            path: path.to_owned(),
            source,
        };
        let text = toml::to_string(self).map_err(|error| OperatorError::Encode {
            what: "the operator file",
            reason: error.to_string(),
        })?;
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)
                .map_err(|source| failed("create the directory of", source))?;
        }

        let mut staging = OsString::from(path.as_os_str());
        staging.push(".new");
        let staging = PathBuf::from(staging);
        // A file left by an interrupted write may have other permissions; start from none.
        match fs::remove_file(&staging) {
            Err(error) if error.kind() != ErrorKind::NotFound => {
                return Err(failed("remove the stale copy of", error));
            }

            _ => {}
        }

        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options
            .open(&staging)
            .map_err(|source| failed("write", source))?;
        file.write_all(text.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|source| failed("write", source))?;
        fs::rename(&staging, path).map_err(|source| failed("replace", source))
    }
}

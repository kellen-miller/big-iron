//! Certificates issued by an authority to a fresh key, for the tests that need an identity or
//! the pieces of one.

use std::error::Error;

use big_iron_identity::{Authority, Identity, IssuedCertificate, PendingIdentity, Role};

/// A fresh key and the certificate `authority` issues it for `role`.
pub(crate) fn issue(
    authority: &Authority,
    role: &Role,
) -> Result<(PendingIdentity, IssuedCertificate), Box<dyn Error>> {
    let pending = PendingIdentity::generate()?;
    let issued = authority.issue(&pending.public_key(), role)?;
    Ok((pending, issued))
}

/// A fresh key that holds the certificate `authority` issues it for `role`, completed against the
/// authority's own fingerprint.
pub(crate) fn issue_identity(
    authority: &Authority,
    role: &Role,
) -> Result<Identity, Box<dyn Error>> {
    let (pending, issued) = issue(authority, role)?;
    let certificate = authority.certificate().clone();
    let fingerprint = certificate.fingerprint();
    Ok(pending.complete(issued, certificate, &fingerprint)?)
}

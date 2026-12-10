//! The authority, the certificates it issues, completing an identity, and stored forms.

use std::error::Error;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use big_iron_identity::{
    Authority, AuthorityCertificate, Identity, IdentityError, IssuedCertificate, PendingIdentity,
    PublicKey, Role, SERVER_NAME,
};
use x509_parser::certificate::X509Certificate;
use x509_parser::extensions::GeneralName;

const DAY: i64 = 24 * 60 * 60;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The DER bytes inside a value serialized as one URL-safe base64 string.
fn der_of<T: serde::Serialize>(value: &T) -> TestResult<Vec<u8>> {
    let text = serde_json::to_value(value)?;
    let text = text.as_str().ok_or("not serialized as a string")?;
    Ok(URL_SAFE_NO_PAD.decode(text)?)
}

/// Every subject alternative name, written as `dns:` or `uri:` followed by the name.
fn names(certificate: &X509Certificate<'_>) -> TestResult<Vec<String>> {
    let extension = certificate
        .subject_alternative_name()?
        .ok_or("no subject alternative names")?;
    Ok(extension
        .value
        .general_names
        .iter()
        .map(|name| match name {
            GeneralName::DNSName(dns) => format!("dns:{dns}"),
            GeneralName::URI(uri) => format!("uri:{uri}"),
            other => format!("other:{other:?}"),
        })
        .collect())
}

/// Whether the certificate allows use as a server and as a client.
fn usages(certificate: &X509Certificate<'_>) -> TestResult<(bool, bool)> {
    let usage = certificate
        .extended_key_usage()?
        .ok_or("no extended key usage")?
        .value;
    Ok((usage.server_auth, usage.client_auth))
}

fn now() -> TestResult<i64> {
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    Ok(i64::try_from(seconds)?)
}

fn issue(authority: &Authority, role: &Role) -> TestResult<(PendingIdentity, IssuedCertificate)> {
    let pending = PendingIdentity::generate()?;
    let issued = authority.issue(&pending.public_key(), role)?;
    Ok((pending, issued))
}

#[test]
fn authority_is_a_self_signed_authority_with_path_length_zero() {
    let authority = Authority::create().unwrap();
    let der = der_of(authority.certificate()).unwrap();
    let (rest, certificate) = x509_parser::parse_x509_certificate(&der).unwrap();
    assert!(rest.is_empty());

    assert_eq!(certificate.subject(), certificate.issuer());
    let constraints = certificate.basic_constraints().unwrap().unwrap().value;
    assert!(constraints.ca);
    assert_eq!(constraints.path_len_constraint, Some(0));
    assert!(
        der.len() > 5000,
        "ML-DSA-65 certificate is {} bytes",
        der.len()
    );
}

#[test]
fn machine_certificate_holds_exactly_the_names_issue_sets() {
    let authority = Authority::create().unwrap();
    let (_, issued) = issue(&authority, &Role::Machine { node: 7 }).unwrap();
    let der = der_of(&issued).unwrap();
    let (_, certificate) = x509_parser::parse_x509_certificate(&der).unwrap();

    assert_eq!(
        names(&certificate).unwrap(),
        vec![
            format!("dns:{SERVER_NAME}"),
            "uri:urn:big-iron:machine:7".to_owned()
        ]
    );
    assert_eq!(usages(&certificate).unwrap(), (true, true));
    assert!(!certificate.is_ca());

    let validity = certificate.validity();
    let starts = validity.not_before.timestamp();
    let ends = validity.not_after.timestamp();
    assert!(
        (now().unwrap() - starts - DAY).abs() < 60,
        "starts {starts}"
    );
    assert!(
        (ends - starts - 3652 * DAY).abs() < 60,
        "lasts {}",
        ends - starts
    );
}

#[test]
fn operator_certificate_is_for_clients_only() {
    let authority = Authority::create().unwrap();
    let role = Role::Operator {
        name: "ada_lovelace-1".to_owned(),
    };
    let (_, issued) = issue(&authority, &role).unwrap();
    let der = der_of(&issued).unwrap();
    let (_, certificate) = x509_parser::parse_x509_certificate(&der).unwrap();

    assert_eq!(
        names(&certificate).unwrap(),
        vec!["uri:urn:big-iron:operator:ada_lovelace-1".to_owned()]
    );
    assert_eq!(usages(&certificate).unwrap(), (false, true));
}

#[test]
fn operator_names_are_restricted() {
    let authority = Authority::create().unwrap();
    let key = PendingIdentity::generate().unwrap().public_key();
    let longest = "a".repeat(64);
    assert!(
        authority
            .issue(&key, &Role::Operator { name: longest })
            .is_ok()
    );

    for name in [
        "",
        "has space",
        "dot.ted",
        "ünïcode",
        "slash/",
        &"a".repeat(65),
    ] {
        let refused = authority.issue(
            &key,
            &Role::Operator {
                name: name.to_owned(),
            },
        );
        assert!(
            matches!(refused, Err(IdentityError::OperatorName(_))),
            "{name:?}: {refused:?}"
        );
    }
}

#[test]
fn complete_gives_the_issued_role() {
    let authority = Authority::create().unwrap();
    let role = Role::Machine { node: 3 };
    let (pending, issued) = issue(&authority, &role).unwrap();
    let certificate = authority.certificate().clone();
    let fingerprint = certificate.fingerprint();

    let identity = pending.complete(issued, certificate, &fingerprint).unwrap();
    assert_eq!(identity.role(), &role);
    assert_eq!(identity.authority(), authority.certificate());
}

#[test]
fn complete_refuses_an_authority_with_another_fingerprint() {
    let authority = Authority::create().unwrap();
    let other = Authority::create().unwrap();
    let (pending, issued) = issue(&authority, &Role::Machine { node: 1 }).unwrap();

    let refused = pending.complete(
        issued,
        authority.certificate().clone(),
        &other.certificate().fingerprint(),
    );
    assert!(
        matches!(refused, Err(IdentityError::FingerprintMismatch)),
        "{refused:?}"
    );
}

#[test]
fn complete_refuses_a_certificate_for_another_key() {
    let authority = Authority::create().unwrap();
    let (pending, _) = issue(&authority, &Role::Machine { node: 1 }).unwrap();
    let (_, someone_elses) = issue(&authority, &Role::Machine { node: 1 }).unwrap();
    let certificate = authority.certificate().clone();
    let fingerprint = certificate.fingerprint();

    let refused = pending.complete(someone_elses, certificate, &fingerprint);
    assert!(
        matches!(refused, Err(IdentityError::WrongKey)),
        "{refused:?}"
    );
}

#[test]
fn complete_refuses_a_certificate_from_another_authority() {
    let authority = Authority::create().unwrap();
    let other = Authority::create().unwrap();
    let pending = PendingIdentity::generate().unwrap();
    let issued = other
        .issue(&pending.public_key(), &Role::Machine { node: 1 })
        .unwrap();
    let certificate = authority.certificate().clone();
    let fingerprint = certificate.fingerprint();

    let refused = pending.complete(issued, certificate, &fingerprint);
    assert!(
        matches!(refused, Err(IdentityError::NotIssuedByAuthority(_))),
        "{refused:?}"
    );
}

#[test]
fn authority_round_trips_through_json() {
    let authority = Authority::create().unwrap();
    let text = serde_json::to_string(&authority).unwrap();
    let restored: Authority = serde_json::from_str(&text).unwrap();
    assert_eq!(restored.certificate(), authority.certificate());

    let (pending, issued) = issue(&restored, &Role::Machine { node: 2 }).unwrap();
    let certificate = authority.certificate().clone();
    let fingerprint = certificate.fingerprint();
    pending.complete(issued, certificate, &fingerprint).unwrap();
}

#[test]
fn pending_identity_round_trips_with_the_same_public_key() {
    let pending = PendingIdentity::generate().unwrap();
    assert_eq!(pending.public_key(), pending.public_key());

    let text = serde_json::to_string(&pending).unwrap();
    let restored: PendingIdentity = serde_json::from_str(&text).unwrap();
    assert_eq!(restored.public_key(), pending.public_key());
    assert_eq!(
        restored.public_key().digest(),
        pending.public_key().digest()
    );
}

#[test]
fn identity_round_trips_through_json() {
    let authority = Authority::create().unwrap();
    let role = Role::Operator {
        name: "ada".to_owned(),
    };
    let (pending, issued) = issue(&authority, &role).unwrap();
    let certificate = authority.certificate().clone();
    let fingerprint = certificate.fingerprint();
    let identity = pending.complete(issued, certificate, &fingerprint).unwrap();

    let text = serde_json::to_string(&identity).unwrap();
    let restored: Identity = serde_json::from_str(&text).unwrap();
    assert_eq!(restored.role(), &role);
    assert_eq!(restored.authority(), authority.certificate());
    assert_eq!(serde_json::to_string(&restored).unwrap(), text);
}

#[test]
fn identity_with_a_mismatched_key_does_not_deserialize() {
    let authority = Authority::create().unwrap();
    let role = Role::Machine { node: 4 };
    let (pending, issued) = issue(&authority, &role).unwrap();
    let certificate = authority.certificate().clone();
    let fingerprint = certificate.fingerprint();
    let identity = pending.complete(issued, certificate, &fingerprint).unwrap();

    let mut stored = serde_json::to_value(&identity).unwrap();
    stored["key"] = serde_json::to_value(PendingIdentity::generate().unwrap()).unwrap();
    assert!(serde_json::from_value::<Identity>(stored).is_err());
}

#[test]
fn public_key_round_trips_and_rejects_other_lengths() {
    let key = PendingIdentity::generate().unwrap().public_key();
    let text = serde_json::to_string(&key).unwrap();
    assert_eq!(serde_json::from_str::<PublicKey>(&text).unwrap(), key);

    let mut bytes = der_of(&key).unwrap();
    assert_eq!(bytes.len(), 1952);
    let short = serde_json::to_string(&URL_SAFE_NO_PAD.encode(&bytes[..1951])).unwrap();
    assert!(serde_json::from_str::<PublicKey>(&short).is_err());
    bytes.push(0);
    let long = serde_json::to_string(&URL_SAFE_NO_PAD.encode(&bytes)).unwrap();
    assert!(serde_json::from_str::<PublicKey>(&long).is_err());
    assert!(serde_json::from_str::<PublicKey>("\"not base64!\"").is_err());
}

#[test]
fn digests_of_different_keys_differ() {
    let first = PendingIdentity::generate().unwrap().public_key();
    let second = PendingIdentity::generate().unwrap().public_key();
    assert_ne!(first.digest(), second.digest());
    assert_eq!(first.digest().to_string().len(), 64);
}

#[test]
fn fingerprint_is_shown_as_lowercase_hex() {
    let authority = Authority::create().unwrap();
    let shown = authority.certificate().fingerprint().to_string();
    assert_eq!(shown.len(), 64);
    assert!(
        shown
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );
}

#[test]
fn authority_certificate_from_serde_keeps_its_fingerprint() {
    let authority = Authority::create().unwrap();
    let text = serde_json::to_string(authority.certificate()).unwrap();
    let restored: AuthorityCertificate = serde_json::from_str(&text).unwrap();
    assert_eq!(
        restored.fingerprint(),
        authority.certificate().fingerprint()
    );
}

#[test]
fn debug_output_holds_no_private_key() {
    let authority = Authority::create().unwrap();
    let pending = PendingIdentity::generate().unwrap();
    let stored_pending = serde_json::to_value(&pending).unwrap();
    let stored_authority = serde_json::to_value(&authority).unwrap();

    let pending_key = stored_pending.as_str().unwrap();
    let authority_key = stored_authority["key"].as_str().unwrap();
    assert!(!format!("{pending:?}").contains(pending_key));
    assert!(!format!("{authority:?}").contains(authority_key));
}

#[test]
fn one_key_may_ask_again_after_a_lost_answer() {
    // Two certificates for one key are distinct (random serial numbers), and both complete.
    let authority = Authority::create().unwrap();
    let pending = PendingIdentity::generate().unwrap();
    let role = Role::Machine { node: 9 };
    let first = authority.issue(&pending.public_key(), &role).unwrap();
    let second = authority.issue(&pending.public_key(), &role).unwrap();
    assert_ne!(first, second);

    let certificate = authority.certificate().clone();
    let fingerprint = certificate.fingerprint();
    let restored: PendingIdentity =
        serde_json::from_value(serde_json::to_value(&pending).unwrap()).unwrap();
    pending
        .complete(first, certificate.clone(), &fingerprint)
        .unwrap();
    restored
        .complete(second, certificate, &fingerprint)
        .unwrap();
}

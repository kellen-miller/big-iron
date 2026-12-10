//! Enrollment strings and secret digests.

use std::error::Error;
use std::net::SocketAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use big_iron_identity::{
    Authority, Enrollment, EnrollmentId, EnrollmentKind, IdentityError, MAINFRAME_PORT,
    SecretDigest,
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// Where the endpoint count sits in the decoded bytes.
const COUNT_AT: usize = 1 + 8 + 32 + 1 + 32 + 8;

fn endpoints() -> Vec<SocketAddr> {
    vec![
        SocketAddr::from(([10, 0, 0, 1], MAINFRAME_PORT)),
        SocketAddr::from(([0xfd00, 0, 0, 0, 0, 0, 0, 2], MAINFRAME_PORT)),
    ]
}

fn enrollment(kind: EnrollmentKind) -> TestResult<Enrollment> {
    let authority = Authority::create()?.certificate().fingerprint();
    Ok(Enrollment::create(
        kind,
        authority,
        endpoints(),
        Duration::from_secs(3600),
    )?)
}

/// The decoded bytes of an enrollment string.
fn decoded(enrollment: &Enrollment) -> TestResult<Vec<u8>> {
    Ok(URL_SAFE_NO_PAD.decode(enrollment.to_string())?)
}

#[test]
fn enrollment_round_trips_through_its_text() -> TestResult {
    for kind in [EnrollmentKind::Machine, EnrollmentKind::Operator] {
        let enrollment = enrollment(kind)?;
        let parsed: Enrollment = enrollment.to_string().parse()?;
        assert_eq!(parsed, enrollment);
        assert_eq!(parsed.kind, kind);
        assert_eq!(parsed.endpoints, endpoints());
        assert!(enrollment.secret_digest().matches(&parsed.secret));
    }

    Ok(())
}

#[test]
fn text_is_one_short_line() -> TestResult {
    let text = enrollment(EnrollmentKind::Machine)?.to_string();
    assert!(text.len() < 300, "{} characters", text.len());
    assert!(!text.contains(['\n', '\r', ' ', '=']));
    Ok(())
}

#[test]
fn expiry_is_lifetime_from_now() -> TestResult {
    let enrollment = enrollment(EnrollmentKind::Machine)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    assert!(enrollment.expires_at.abs_diff(now + 3600) <= 5);
    Ok(())
}

#[test]
fn first_byte_is_the_format_version() -> TestResult {
    let bytes = decoded(&enrollment(EnrollmentKind::Machine)?)?;
    assert_eq!(bytes[0], 1);
    Ok(())
}

#[test]
fn another_version_is_rejected() -> TestResult {
    let mut bytes = decoded(&enrollment(EnrollmentKind::Machine)?)?;
    bytes[0] = 2;
    let refused = URL_SAFE_NO_PAD.encode(&bytes).parse::<Enrollment>();
    assert!(
        matches!(refused, Err(IdentityError::Enrollment(_))),
        "{refused:?}"
    );
    Ok(())
}

#[test]
fn truncated_text_is_rejected() -> TestResult {
    let bytes = decoded(&enrollment(EnrollmentKind::Machine)?)?;
    for length in [0, 1, 40, bytes.len() - 1] {
        let refused = URL_SAFE_NO_PAD
            .encode(&bytes[..length])
            .parse::<Enrollment>();
        assert!(refused.is_err(), "length {length}");
    }

    let text = enrollment(EnrollmentKind::Machine)?.to_string();
    assert!(text[..text.len() - 4].parse::<Enrollment>().is_err());
    Ok(())
}

#[test]
fn trailing_bytes_are_rejected() -> TestResult {
    let mut bytes = decoded(&enrollment(EnrollmentKind::Machine)?)?;
    bytes.push(0);
    let refused = URL_SAFE_NO_PAD.encode(&bytes).parse::<Enrollment>();
    assert!(
        matches!(refused, Err(IdentityError::Enrollment(_))),
        "{refused:?}"
    );
    Ok(())
}

#[test]
fn oversized_input_is_rejected() -> TestResult {
    assert!("A".repeat(4096).parse::<Enrollment>().is_err());

    let authority = Authority::create()?.certificate().fingerprint();
    let many = vec![SocketAddr::from(([10, 0, 0, 1], MAINFRAME_PORT)); 9];
    let refused = Enrollment::create(
        EnrollmentKind::Machine,
        authority,
        many,
        Duration::from_secs(60),
    );
    assert!(refused.is_err());

    // A count above the limit is refused even when that many endpoints follow.
    let mut bytes = decoded(&enrollment(EnrollmentKind::Machine)?)?;
    bytes[COUNT_AT] = 9;
    let endpoint = bytes[COUNT_AT + 1..COUNT_AT + 8].to_vec();
    for _ in 0..7 {
        bytes.extend_from_slice(&endpoint);
    }

    assert!(
        URL_SAFE_NO_PAD
            .encode(&bytes)
            .parse::<Enrollment>()
            .is_err()
    );
    Ok(())
}

#[test]
fn text_that_is_not_base64_is_rejected() {
    assert!("not an enrollment!".parse::<Enrollment>().is_err());
    assert!("".parse::<Enrollment>().is_err());
}

#[test]
fn secret_digest_matches_only_its_secret() -> TestResult {
    let first = enrollment(EnrollmentKind::Machine)?;
    let second = enrollment(EnrollmentKind::Machine)?;
    assert!(first.secret_digest().matches(&first.secret));
    assert!(!first.secret_digest().matches(&second.secret));
    assert_ne!(first.secret_digest(), second.secret_digest());
    Ok(())
}

#[test]
fn secret_digest_and_id_round_trip_through_json() -> TestResult {
    let enrollment = enrollment(EnrollmentKind::Operator)?;
    let digest = enrollment.secret_digest();
    let text = serde_json::to_string(&digest)?;
    assert_eq!(serde_json::from_str::<SecretDigest>(&text)?, digest);

    let text = serde_json::to_string(&enrollment.id)?;
    assert_eq!(serde_json::from_str::<EnrollmentId>(&text)?, enrollment.id);
    assert_eq!(enrollment.id.to_string().len(), 16);
    Ok(())
}

#[test]
fn debug_output_holds_no_secret() -> TestResult {
    let enrollment = enrollment(EnrollmentKind::Machine)?;
    let bytes = decoded(&enrollment)?;
    let secret = &bytes[9..41];
    let shown = format!("{enrollment:?}");
    assert!(shown.contains("EnrollmentSecret(..)"));
    let start = format!("{}, {}, {}, {}", secret[0], secret[1], secret[2], secret[3]);
    assert!(!shown.contains(&start));
    Ok(())
}

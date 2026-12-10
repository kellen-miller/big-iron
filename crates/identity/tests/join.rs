//! Join addresses, join codes and the text forms of fingerprints.

use std::error::Error;
use std::net::SocketAddr;

use big_iron_identity::{
    Authority, AuthorityFingerprint, IdentityError, JoinAddress, JoinCode, KeyDigest,
    MAINFRAME_PORT, PendingIdentity,
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// 64 hex digits: `prefix` followed by zeros.
fn hex(prefix: &str) -> String {
    format!("{prefix:0<64}")
}

fn fingerprint() -> TestResult<AuthorityFingerprint> {
    Ok(Authority::create()?.certificate().fingerprint())
}

fn is_malformed<T: std::fmt::Debug>(result: &Result<T, IdentityError>) -> bool {
    matches!(result, Err(IdentityError::Malformed { .. }))
}

#[test]
fn a_join_address_round_trips_with_one_and_with_three_endpoints() -> TestResult {
    let one = vec![SocketAddr::from(([10, 10, 0, 1], MAINFRAME_PORT))];
    let three = vec![
        SocketAddr::from(([10, 10, 0, 1], MAINFRAME_PORT)),
        SocketAddr::from(([0xfd00, 0, 0, 0, 0, 0, 0, 2], MAINFRAME_PORT)),
        SocketAddr::from(([192, 0, 2, 7], 8443)),
    ];
    for endpoints in [one, three] {
        let address = JoinAddress {
            authority: fingerprint()?,
            endpoints,
        };
        let text = address.to_string();
        assert_eq!(text.parse::<JoinAddress>()?, address, "{text}");
    }

    Ok(())
}

#[test]
fn a_join_address_is_the_fingerprint_an_at_sign_and_the_endpoints() -> TestResult {
    let authority = fingerprint()?;
    let address = JoinAddress {
        authority,
        endpoints: vec![
            SocketAddr::from(([10, 10, 0, 1], 7443)),
            SocketAddr::from(([10, 10, 0, 2], 7443)),
        ],
    };
    assert_eq!(
        address.to_string(),
        format!("{authority}@10.10.0.1:7443,10.10.0.2:7443")
    );

    // Either case is read for the fingerprint.
    let upper = format!("{}@10.10.0.1:7443", authority.to_string().to_uppercase());
    assert_eq!(upper.parse::<JoinAddress>()?.authority, authority);
    Ok(())
}

#[test]
fn malformed_join_addresses_are_rejected() -> TestResult {
    let authority = fingerprint()?.to_string();
    let nine = ["10.0.0.1:7443"; 9].join(",");
    let eight = ["10.0.0.1:7443"; 8].join(",");
    assert_eq!(
        format!("{authority}@{eight}")
            .parse::<JoinAddress>()?
            .endpoints
            .len(),
        8
    );

    for text in [
        // No `@`.
        format!("{authority}10.0.0.1:7443"),
        authority.clone(),
        // A fingerprint that is not exactly 64 hex digits.
        format!("{}@10.0.0.1:7443", &authority[..63]),
        format!("{authority}0@10.0.0.1:7443"),
        format!("{}g@10.0.0.1:7443", &authority[..63]),
        "@10.0.0.1:7443".to_owned(),
        // No endpoint.
        format!("{authority}@"),
        // More than 8 endpoints.
        format!("{authority}@{nine}"),
        // An endpoint that is not ip:port.
        format!("{authority}@machine.example:7443"),
        format!("{authority}@10.0.0.1"),
        format!("{authority}@10.0.0.1:7443,"),
        format!("{authority}@10.0.0.1:7443,,10.0.0.2:7443"),
        format!("{authority}@10.0.0.1:99999"),
        // Whitespace anywhere.
        format!("{authority}@10.0.0.1:7443 "),
        format!(" {authority}@10.0.0.1:7443"),
        format!("{authority}@10.0.0.1:7443,\t10.0.0.2:7443"),
        format!("{authority}@10.0.0.1:7443\n"),
    ] {
        let refused = text.parse::<JoinAddress>();
        assert!(is_malformed(&refused), "{text:?}: {refused:?}");
    }

    Ok(())
}

#[test]
fn a_join_code_round_trips_through_its_text() -> TestResult {
    let code = PendingIdentity::generate()?.public_key().digest().code();
    let text = code.to_string();
    assert_eq!(text.len(), 24);
    assert_eq!(text.matches('-').count(), 4);
    assert_eq!(text.parse::<JoinCode>()?, code);
    Ok(())
}

#[test]
fn a_join_code_is_read_as_a_person_types_it() -> TestResult {
    let code: JoinCode = "K7QF-2M9X-PTRA-4WZC-81DN".parse()?;
    assert_eq!(code.to_string(), "K7QF-2M9X-PTRA-4WZC-81DN");
    for typed in [
        "k7qf2m9xptra4wzc81dn",
        "K7QF2M9XPTRA4WZC81DN",
        "k7qf-2m9x-ptra-4wzc-81dn",
        "K7QF-2M9X-PTRA-4WZC-8lDN",
        "K7QF-2M9X-PTRA-4WZC-8LDN",
        "K7QF-2M9X-PTRA-4WZC-8iDN",
        "-K7QF--2M9X-PTRA-4WZC-81DN-",
    ] {
        assert_eq!(typed.parse::<JoinCode>()?, code, "{typed}");
    }

    let zero: JoinCode = "K7QF-2M9X-PTRA-4WZC-80DN".parse()?;
    assert_ne!(zero, code);
    assert_eq!("K7QF-2M9X-PTRA-4WZC-8ODN".parse::<JoinCode>()?, zero);
    assert_eq!("k7qf-2m9x-ptra-4wzc-8odn".parse::<JoinCode>()?, zero);
    Ok(())
}

#[test]
fn malformed_join_codes_are_rejected() {
    for text in [
        "K7QF-2M9X-PTRA-4WZC-81D",
        "K7QF-2M9X-PTRA-4WZC-81DNA",
        "K7QF-2M9X-PTRA-4WZC-81DU",
        "K7QF 2M9X PTRA 4WZC 81DN",
        "K7QF-2M9X-PTRA-4WZC-81D!",
        "K7QF-2M9X-PTRA-4WZC-81DÑ",
        "",
        "--------------------",
    ] {
        let refused = text.parse::<JoinCode>();
        assert!(is_malformed(&refused), "{text:?}: {refused:?}");
    }
}

#[test]
fn the_first_symbol_holds_the_top_five_bits() -> TestResult {
    let zeros: KeyDigest = hex("").parse()?;
    assert_eq!(zeros.code().to_string(), "0000-0000-0000-0000-0000");
    let ones: KeyDigest = "f".repeat(64).parse()?;
    assert_eq!(ones.code().to_string(), "ZZZZ-ZZZZ-ZZZZ-ZZZZ-ZZZZ");

    // 0x08 is 00001000: the top five bits are 1.
    let first: KeyDigest = hex("08").parse()?;
    assert_eq!(first.code().to_string(), "1000-0000-0000-0000-0000");
    // Bit 100 is the lowest bit of the 25th hex digit.
    let last: KeyDigest = hex("0000000000000000000000001").parse()?;
    assert_eq!(last.code().to_string(), "0000-0000-0000-0000-0001");
    Ok(())
}

#[test]
fn a_join_code_is_exactly_the_first_100_bits_of_the_digest() -> TestResult {
    let base = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let digest: KeyDigest = base.parse()?;
    let with_digit = |position: usize, digit: char| -> TestResult<KeyDigest> {
        let mut text = base.to_owned();
        text.replace_range(position - 1..position, &digit.to_string());
        Ok(text.parse()?)
    };

    // The last hex digit differs.
    let last = with_digit(64, '0')?;
    assert_ne!(last, digest);
    assert_eq!(last.code(), digest.code());

    // The 25th hex digit holds bits 97 to 100.
    let inside = with_digit(25, '9')?;
    assert_ne!(inside, digest);
    assert_ne!(inside.code(), digest.code());

    // The 26th hex digit holds bits 101 to 104.
    let after = with_digit(26, '0')?;
    assert_ne!(after, digest);
    assert_eq!(after.code(), digest.code());
    Ok(())
}

#[test]
fn key_digests_and_fingerprints_round_trip_through_their_text() -> TestResult {
    let digest = PendingIdentity::generate()?.public_key().digest();
    let text = digest.to_string();
    assert_eq!(text.parse::<KeyDigest>()?, digest);
    assert_eq!(text.to_uppercase().parse::<KeyDigest>()?, digest);

    let authority = fingerprint()?;
    let text = authority.to_string();
    assert_eq!(text.parse::<AuthorityFingerprint>()?, authority);
    assert_eq!(
        text.to_uppercase().parse::<AuthorityFingerprint>()?,
        authority
    );
    Ok(())
}

#[test]
fn malformed_key_digests_and_fingerprints_are_rejected() {
    let good = hex("ab");
    for text in [
        &good[..63],
        &format!("{good}0"),
        &format!("{}g", &good[..63]),
        &format!("{}+", &good[..63]),
        &format!("{} ", &good[..63]),
        "",
    ] {
        let digest = text.parse::<KeyDigest>();
        assert!(is_malformed(&digest), "{text:?}: {digest:?}");
        let fingerprint = text.parse::<AuthorityFingerprint>();
        assert!(is_malformed(&fingerprint), "{text:?}: {fingerprint:?}");
    }
}

#[test]
fn each_value_serializes_as_its_text() -> TestResult {
    let digest = PendingIdentity::generate()?.public_key().digest();
    let authority = fingerprint()?;
    let code = digest.code();

    assert_eq!(
        serde_json::to_value(digest)?,
        serde_json::Value::String(digest.to_string())
    );
    assert_eq!(
        serde_json::to_value(authority)?,
        serde_json::Value::String(authority.to_string())
    );
    assert_eq!(
        serde_json::to_value(code)?,
        serde_json::Value::String(code.to_string())
    );

    assert_eq!(
        serde_json::from_value::<KeyDigest>(serde_json::to_value(digest)?)?,
        digest
    );
    assert_eq!(
        serde_json::from_value::<AuthorityFingerprint>(serde_json::to_value(authority)?)?,
        authority
    );
    assert_eq!(
        serde_json::from_value::<JoinCode>(serde_json::to_value(code)?)?,
        code
    );
    assert!(serde_json::from_str::<KeyDigest>("\"not hex\"").is_err());
    assert!(serde_json::from_str::<JoinCode>("\"UUUU\"").is_err());
    Ok(())
}

#[test]
fn a_malformed_value_says_which_and_why() {
    let refused = "K7QF"
        .parse::<JoinCode>()
        .err()
        .map(|error| error.to_string());
    assert_eq!(
        refused.as_deref(),
        Some("malformed join code: is shorter than 20 symbols")
    );

    let refused = "abc"
        .parse::<JoinAddress>()
        .err()
        .map(|error| error.to_string());
    assert_eq!(
        refused.as_deref(),
        Some("malformed join address: has no '@' between the fingerprint and the endpoints")
    );
}

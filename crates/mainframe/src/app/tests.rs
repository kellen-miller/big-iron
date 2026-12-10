use super::{AppName, Component, InvalidAppName};

#[test]
fn app_names_follow_the_rule() {
    let longest = format!("a{}", "9".repeat(62));
    for name in ["a", "hello", "hello-world-2", "x-", longest.as_str()] {
        let parsed: AppName = name.parse().expect(name);
        assert_eq!(parsed.as_str(), name);
    }

    let too_long = "a".repeat(64);
    for name in [
        "",
        "Hello",
        "2fast",
        "-dash",
        "under_score",
        "dot.ted",
        "has space",
        "ünïcode",
        too_long.as_str(),
    ] {
        assert_eq!(name.parse::<AppName>(), Err(InvalidAppName), "{name:?}");
    }
}

#[test]
fn an_app_name_is_checked_when_built_from_a_string() {
    let read = AppName::try_from("hello".to_owned()).expect("valid");
    assert_eq!(String::from(read), "hello");
    assert_eq!(AppName::try_from("Hello".to_owned()), Err(InvalidAppName));
    assert_eq!(AppName::try_from(String::new()), Err(InvalidAppName));
}

#[test]
fn the_digest_is_sha_256_of_the_bytes() {
    let component = Component::new(b"abc".to_vec());

    assert_eq!(
        component.digest_hex(),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(component.digest()[0], 0xba);
}

#[test]
fn a_clone_shares_the_bytes() {
    let component = Component::new(vec![7; 4096]);
    let clone = component.clone();

    assert_eq!(clone.bytes().as_ptr(), component.bytes().as_ptr());
}

#[test]
fn debug_shows_the_length_and_digest_not_the_bytes() {
    let component = Component::new(vec![0xab; 4096]);
    let debug = format!("{component:?}");

    assert!(debug.contains("len: 4096"), "{debug}");
    assert!(debug.contains(&component.digest_hex()), "{debug}");
    assert!(debug.len() < 200, "{debug}");
}

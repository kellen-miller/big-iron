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
fn an_app_name_is_checked_when_read_from_json() {
    let read: AppName = serde_json::from_str("\"hello\"").expect("valid");
    assert_eq!(read.as_str(), "hello");
    assert_eq!(serde_json::to_string(&read).expect("json"), "\"hello\"");

    assert!(serde_json::from_str::<AppName>("\"Hello\"").is_err());
    assert!(serde_json::from_str::<AppName>("\"\"").is_err());
}

#[test]
fn a_component_is_base64_text_in_json_and_reads_back_with_its_digest() {
    let bytes: Vec<u8> = (0..1024_u32)
        .map(|index| u8::try_from(index % 251).expect("byte"))
        .collect();
    let component = Component::new(bytes.clone());

    let json = serde_json::to_string(&component).expect("json");
    assert!(json.starts_with('"'), "{json}");
    assert!(json.len() < 1536, "{} bytes", json.len());

    let read: Component = serde_json::from_str(&json).expect("read back");
    assert_eq!(read.bytes(), bytes.as_slice());
    assert_eq!(read.digest(), component.digest());
    assert_eq!(read, component);
}

#[test]
fn a_component_that_is_not_base64_is_refused() {
    assert!(serde_json::from_str::<Component>("\"not base64!\"").is_err());
    assert!(serde_json::from_str::<Component>("[1, 2, 3]").is_err());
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

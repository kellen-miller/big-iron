use big_iron_identity::Authority;

use super::MainframeStatus;
use crate::state::{AppStatusLine, MachineStatus, MachineStatusLine, Status, StorageStatus};

#[test]
fn mainframe_status_has_the_status_fields_at_the_top_level_and_reads_back_equal() {
    let answer = MainframeStatus {
        status: Status {
            machines: vec![MachineStatusLine {
                node: 1,
                name: "first".to_owned(),
                address: "192.0.2.1:7443".parse().expect("address"),
                arch: "aarch64".to_owned(),
                status: MachineStatus::Up,
                voter: true,
            }],
            voters: vec![1],
            apps: vec![AppStatusLine {
                name: "hello".parse().expect("app name"),
                port: 8080,
                placed_on: Some("first".to_owned()),
                digest: "ab".repeat(32),
            }],
            storage: StorageStatus {
                used: 1024,
                budget: 2048,
            },
        },
        leader: Some("first".to_owned()),
        authority: Authority::create()
            .expect("authority")
            .certificate()
            .fingerprint(),
        connected: true,
    };

    let json = serde_json::to_value(&answer).expect("json");
    let mut keys: Vec<&str> = json
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "apps",
            "authority",
            "connected",
            "leader",
            "machines",
            "storage",
            "voters"
        ]
    );
    assert_eq!(json["authority"], answer.authority.to_string());
    assert_eq!(json["voters"], serde_json::json!([1]));
    assert_eq!(json["connected"], true);

    let read: MainframeStatus = serde_json::from_value(json).expect("read back");
    assert_eq!(read, answer);
}

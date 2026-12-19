use std::collections::BTreeSet;

use big_iron_identity::{Authority, JoinCode, KeyDigest, PendingIdentity};
use big_iron_proto::generated::bigiron::v1 as proto;

use super::{
    Claim, Command, InvalidInfo, MAX_COMMISSIONS, MachineCommand, MachineInfo, MachineStatus,
    NodeId, OperatorGrant, Outcome, State,
};
use crate::wire::encode_state;

const FOUNDER: NodeId = 10;
/// Seconds since the Unix epoch at which the tests issue commissions.
const NOW: u64 = 1_800_000_000;
/// How long a commission lasts in these tests.
const LIFETIME: u64 = 900;

/// A machine named `name`, of the CPU type `aarch64`, at an address that is never dialed. The
/// tests of the other modules that need a machine use it too.
pub(crate) fn info(name: &str) -> MachineInfo {
    MachineInfo {
        name: name.to_owned(),
        address: "192.0.2.1:7443".parse().expect("address"),
        arch: "aarch64".to_owned(),
    }
}

/// The nodes as a set.
pub(crate) fn set(nodes: &[NodeId]) -> BTreeSet<NodeId> {
    nodes.iter().copied().collect()
}

fn key() -> KeyDigest {
    PendingIdentity::generate()
        .expect("key")
        .public_key()
        .digest()
}

fn found(authority: &Authority, operator: KeyDigest) -> Command {
    Command::Found {
        authority: authority.clone(),
        founder: FOUNDER,
        info: info("founder"),
        operator: OperatorGrant {
            name: "ada".to_owned(),
            key: operator,
        },
    }
}

/// A founded mainframe whose founder is already the only voter, as after the group's first
/// membership entry, and the operator key it was founded with.
fn founded() -> (State, Authority, KeyDigest) {
    let authority = Authority::create().expect("authority");
    let operator = key();
    let mut state = State::default();
    state.set_membership(vec![set(&[FOUNDER])], BTreeSet::new());
    assert_eq!(state.apply(&found(&authority, operator)), Outcome::Applied);
    (state, authority, operator)
}

fn commission(code: JoinCode, issued_at: u64, expires_at: u64) -> Command {
    Command::Machine(MachineCommand::Commission {
        code,
        issued_at,
        expires_at,
    })
}

fn admit(key: KeyDigest, node: NodeId, name: &str, now: u64) -> Command {
    Command::Machine(MachineCommand::Admit {
        key,
        node,
        info: info(name),
        now,
    })
}

fn mark_down(node: NodeId) -> Command {
    Command::Machine(MachineCommand::MarkDown { node })
}

/// Commissions a fresh key's code at `NOW` and admits that key as `node`.
fn join(state: &mut State, node: NodeId, name: &str) -> KeyDigest {
    let key = key();
    assert_eq!(
        state.apply(&commission(key.code(), NOW, NOW + LIFETIME)),
        Outcome::Applied
    );
    assert_eq!(state.apply(&admit(key, node, name, NOW)), Outcome::Applied);
    key
}

/// Two key digests that share their first 100 bits and differ after them.
fn same_code_pair() -> (KeyDigest, KeyDigest) {
    let base = "3f9a00112233445566778899a0bbccddeeff00112233445566778899aabbccdd";
    let first: KeyDigest = base.parse().expect("first");
    let second: KeyDigest = format!("{}7{}", &base[..25], &base[26..])
        .parse()
        .expect("second");
    assert_ne!(first, second);
    assert_eq!(first.code(), second.code());
    (first, second)
}

fn is_rejected(outcome: &Outcome) -> bool {
    matches!(outcome, Outcome::Rejected { .. })
}

/// Applies `command`, asserts that it is rejected, and that the state did not change at all: the
/// encoded protobuf compares whole states, and is never printed, since it holds a private key.
fn assert_rejected_without_change(state: &mut State, command: &Command) {
    let before = encode_state(state);
    let outcome = state.apply(command);
    assert!(is_rejected(&outcome), "{command}: {outcome:?}");
    assert!(encode_state(state) == before, "{command} changed the state");
}

/// As [`assert_rejected_without_change`], and the rejection gives `reason`.
fn assert_rejected_for(state: &mut State, command: &Command, reason: &str) {
    let before = encode_state(state);
    let outcome = state.apply(command);
    assert_eq!(
        outcome,
        Outcome::Rejected {
            reason: reason.to_owned()
        },
        "{command}"
    );
    assert!(encode_state(state) == before, "{command} changed the state");
}

#[test]
fn found_stores_the_authority_registers_the_founder_and_admits_the_operator() {
    let (state, authority, operator) = founded();

    assert_eq!(
        state.authority().map(Authority::certificate),
        Some(authority.certificate())
    );
    let founder = state.machine(FOUNDER).expect("founder");
    assert_eq!(founder.info, info("founder"));
    assert_eq!(founder.status, MachineStatus::Up);
    assert_eq!(
        state.admission(&operator),
        Some(&Claim::Operator {
            name: "ada".to_owned()
        })
    );
}

#[test]
fn found_registers_a_founder_that_is_not_a_member_as_joining() {
    let authority = Authority::create().expect("authority");
    let mut state = State::default();

    assert_eq!(state.apply(&found(&authority, key())), Outcome::Applied);
    assert_eq!(
        state.machine(FOUNDER).map(|record| record.status),
        Some(MachineStatus::Joining)
    );
}

#[test]
fn a_second_found_is_rejected() {
    let (mut state, _, _) = founded();
    let second = Command::Found {
        authority: Authority::create().expect("authority"),
        founder: 11,
        info: info("second"),
        operator: OperatorGrant {
            name: "eve".to_owned(),
            key: key(),
        },
    };

    assert_rejected_without_change(&mut state, &second);
    assert!(state.machine(11).is_none());
}

#[test]
fn found_with_details_outside_the_rules_is_rejected() {
    let authority = Authority::create().expect("authority");
    let mut bad_name = found(&authority, key());
    if let Command::Found { info, .. } = &mut bad_name {
        info.name = "has space".to_owned();
    }

    let mut bad_arch = found(&authority, key());
    if let Command::Found { info, .. } = &mut bad_arch {
        info.arch = "x86-64".to_owned();
    }

    let mut bad_operator = found(&authority, key());
    if let Command::Found { operator, .. } = &mut bad_operator {
        operator.name = "dot.ted".to_owned();
    }

    let mut state = State::default();
    for command in [bad_name, bad_arch, bad_operator] {
        assert_rejected_without_change(&mut state, &command);
    }

    assert!(state.authority().is_none());
}

#[test]
fn every_other_command_is_rejected_before_found() {
    let mut state = State::default();
    let joiner = key();
    let commands = [
        commission(joiner.code(), NOW, NOW + LIFETIME),
        admit(joiner, 20, "joiner", NOW),
        mark_down(FOUNDER),
    ];

    for command in &commands {
        assert_rejected_without_change(&mut state, command);
    }

    assert_eq!(state.commission(&joiner.code()), None);
    assert_eq!(state.machines().count(), 0);
}

#[test]
fn a_commission_is_recorded_with_its_expiry() {
    let (mut state, _, _) = founded();
    let code = key().code();

    assert_eq!(
        state.apply(&commission(code, NOW, NOW + LIFETIME)),
        Outcome::Applied
    );
    assert_eq!(state.commission(&code), Some(NOW + LIFETIME));
}

#[test]
fn a_commission_that_does_not_expire_after_it_is_issued_is_rejected() {
    let (mut state, _, _) = founded();
    let old = key().code();
    assert_eq!(
        state.apply(&commission(old, NOW, NOW + 10)),
        Outcome::Applied
    );

    // Issued after `old` expired, so applying it would drop `old`; rejected, it drops nothing.
    let code = key().code();
    assert_rejected_without_change(&mut state, &commission(code, NOW + 20, NOW + 20));
    assert_rejected_without_change(&mut state, &commission(code, NOW + 20, NOW + 19));
    assert_eq!(state.commission(&code), None);
    assert_eq!(state.commission(&old), Some(NOW + 10));
}

#[test]
fn commissioning_a_code_again_replaces_its_expiry() {
    let (mut state, _, _) = founded();
    let code = key().code();
    assert_eq!(
        state.apply(&commission(code, NOW, NOW + LIFETIME)),
        Outcome::Applied
    );

    assert_eq!(
        state.apply(&commission(code, NOW + 1, NOW + 2 * LIFETIME)),
        Outcome::Applied
    );
    assert_eq!(state.commission(&code), Some(NOW + 2 * LIFETIME));

    assert_eq!(
        state.apply(&commission(code, NOW + 2, NOW + 60)),
        Outcome::Applied
    );
    assert_eq!(state.commission(&code), Some(NOW + 60));

    // Long after it expired, it is commissioned again.
    let later = NOW + 10 * LIFETIME;
    assert_eq!(
        state.apply(&commission(code, later, later + LIFETIME)),
        Outcome::Applied
    );
    assert_eq!(state.commission(&code), Some(later + LIFETIME));
}

#[test]
fn the_65th_live_commission_is_rejected_and_changes_nothing() {
    let (mut state, _, _) = founded();
    let codes: Vec<JoinCode> = (0..MAX_COMMISSIONS).map(|_| key().code()).collect();
    for code in &codes {
        assert_eq!(
            state.apply(&commission(*code, NOW, NOW + LIFETIME)),
            Outcome::Applied
        );
    }

    let extra = key().code();
    assert_rejected_without_change(&mut state, &commission(extra, NOW + 1, NOW + LIFETIME));
    assert_eq!(state.commission(&extra), None);

    // One that is already commissioned is still renewed.
    assert_eq!(
        state.apply(&commission(codes[0], NOW + 1, NOW + 2 * LIFETIME)),
        Outcome::Applied
    );
    assert_eq!(state.commission(&codes[0]), Some(NOW + 2 * LIFETIME));
}

#[test]
fn a_commission_issued_after_older_ones_expired_drops_them_and_makes_room() {
    let (mut state, _, _) = founded();
    let short: Vec<JoinCode> = (0..MAX_COMMISSIONS - 1).map(|_| key().code()).collect();
    for code in &short {
        assert_eq!(
            state.apply(&commission(*code, NOW, NOW + 60)),
            Outcome::Applied
        );
    }

    let long = key().code();
    assert_eq!(
        state.apply(&commission(long, NOW, NOW + LIFETIME)),
        Outcome::Applied
    );
    assert!(is_rejected(&state.apply(&commission(
        key().code(),
        NOW + 59,
        NOW + LIFETIME
    ))));

    // At `NOW + 60` the short ones are no longer live: they are dropped and there is room.
    let newcomer = key().code();
    assert_eq!(
        state.apply(&commission(newcomer, NOW + 60, NOW + 60 + LIFETIME)),
        Outcome::Applied
    );
    assert!(short.iter().all(|code| state.commission(code).is_none()));
    assert_eq!(state.commission(&long), Some(NOW + LIFETIME));
    assert_eq!(state.commission(&newcomer), Some(NOW + 60 + LIFETIME));
}

#[test]
fn admitting_without_a_commission_is_rejected() {
    let (mut state, _, _) = founded();

    assert_rejected_without_change(&mut state, &admit(key(), 20, "joiner", NOW));
    assert!(state.machine(20).is_none());
}

#[test]
fn a_commission_must_expire_after_the_admission() {
    let (mut state, _, _) = founded();
    let joiner = key();
    assert_eq!(
        state.apply(&commission(joiner.code(), NOW, NOW + LIFETIME)),
        Outcome::Applied
    );

    assert_rejected_without_change(&mut state, &admit(joiner, 20, "joiner", NOW + LIFETIME));
    assert_eq!(
        state.apply(&admit(joiner, 20, "joiner", NOW + LIFETIME - 1)),
        Outcome::Applied
    );
}

#[test]
fn an_admission_registers_a_joining_machine_and_records_the_claim() {
    let (mut state, _, _) = founded();
    let joiner = join(&mut state, 20, "joiner");

    let record = state.machine(20).expect("joiner");
    assert_eq!(record.status, MachineStatus::Joining);
    assert_eq!(record.info, info("joiner"));
    assert_eq!(
        state.admission(&joiner),
        Some(&Claim::Machine {
            node: 20,
            info: info("joiner")
        })
    );
    assert_eq!(state.commission(&joiner.code()), None);
}

#[test]
fn a_machine_that_is_already_a_member_is_registered_as_up() {
    let (mut state, _, _) = founded();
    state.set_membership(vec![set(&[FOUNDER])], set(&[20]));

    join(&mut state, 20, "joiner");
    assert_eq!(
        state.machine(20).map(|record| record.status),
        Some(MachineStatus::Up)
    );
}

#[test]
fn the_commission_is_used_up_so_a_second_key_with_the_same_code_is_rejected() {
    let (mut state, _, _) = founded();
    let (first, second) = same_code_pair();
    assert_eq!(
        state.apply(&commission(first.code(), NOW, NOW + LIFETIME)),
        Outcome::Applied
    );
    assert_eq!(
        state.apply(&admit(first, 20, "joiner", NOW)),
        Outcome::Applied
    );

    assert_rejected_without_change(&mut state, &admit(second, 21, "other", NOW));
    assert_eq!(state.admission(&second), None);
    assert!(state.machine(21).is_none());
}

#[test]
fn the_same_key_and_claim_again_is_applied_and_changes_nothing() {
    let (mut state, _, _) = founded();
    let joiner = join(&mut state, 20, "joiner");
    let before = encode_state(&state);

    assert_eq!(
        state.apply(&admit(joiner, 20, "joiner", NOW + 5 * LIFETIME)),
        Outcome::Applied
    );
    assert!(encode_state(&state) == before);
    assert_eq!(state.machines().count(), 2);
}

#[test]
fn the_same_key_with_another_claim_is_rejected() {
    let (mut state, _, _) = founded();
    let joiner = join(&mut state, 20, "joiner");
    assert_eq!(
        state.apply(&commission(joiner.code(), NOW, NOW + LIFETIME)),
        Outcome::Applied
    );

    assert_rejected_without_change(&mut state, &admit(joiner, 21, "joiner", NOW));
    assert_rejected_without_change(&mut state, &admit(joiner, 20, "renamed", NOW));
    assert!(state.machine(21).is_none());
    assert_eq!(state.machine(20).expect("joiner").info, info("joiner"));
}

#[test]
fn a_node_id_that_was_ever_registered_cannot_be_admitted_again() {
    let (mut state, _, _) = founded();
    join(&mut state, 20, "joiner");
    assert_eq!(state.apply(&mark_down(20)), Outcome::Applied);

    let newcomer = key();
    assert_eq!(
        state.apply(&commission(newcomer.code(), NOW, NOW + LIFETIME)),
        Outcome::Applied
    );
    assert_rejected_without_change(&mut state, &admit(newcomer, 20, "reborn", NOW));
    assert_rejected_without_change(&mut state, &admit(newcomer, FOUNDER, "impostor", NOW));
    assert_eq!(state.commission(&newcomer.code()), Some(NOW + LIFETIME));
    assert_eq!(
        state.machine(20).map(|record| record.status),
        Some(MachineStatus::Down)
    );
}

#[test]
fn the_operator_key_cannot_be_admitted_as_a_machine() {
    let (mut state, _, operator) = founded();
    assert_eq!(
        state.apply(&commission(operator.code(), NOW, NOW + LIFETIME)),
        Outcome::Applied
    );

    assert_rejected_without_change(&mut state, &admit(operator, 20, "joiner", NOW));
    assert_eq!(
        state.admission(&operator),
        Some(&Claim::Operator {
            name: "ada".to_owned()
        })
    );
}

#[test]
fn names_and_cpu_types_outside_the_rules_are_rejected() {
    let longest_name = "n".repeat(64);
    let longest_arch = "a".repeat(16);
    for (name, arch) in [
        ("joiner", "aarch64"),
        ("Joiner-2_b", "x86_64"),
        (longest_name.as_str(), longest_arch.as_str()),
    ] {
        let info = MachineInfo {
            name: name.to_owned(),
            arch: arch.to_owned(),
            ..info("unused")
        };
        assert_eq!(info.validate(), Ok(()), "{name} {arch}");
    }

    let too_long_name = "n".repeat(65);
    let too_long_arch = "a".repeat(17);
    let bad_names = [
        "",
        "has space",
        "dot.ted",
        "ünïcode",
        "slash/",
        &too_long_name,
    ];
    let bad_arches = ["", "x86-64", "arm v8", "ärch", &too_long_arch];
    let (mut state, _, _) = founded();
    for (index, name) in bad_names.iter().enumerate() {
        let info = MachineInfo {
            name: (*name).to_owned(),
            ..info("unused")
        };
        assert_eq!(info.validate(), Err(InvalidInfo::Name), "{name:?}");
        let joiner = key();
        assert_eq!(
            state.apply(&commission(joiner.code(), NOW, NOW + LIFETIME)),
            Outcome::Applied
        );
        let node = 100 + NodeId::try_from(index).expect("index");
        let command = Command::Machine(MachineCommand::Admit {
            key: joiner,
            node,
            info,
            now: NOW,
        });
        assert_rejected_without_change(&mut state, &command);
    }

    for (index, arch) in bad_arches.iter().enumerate() {
        let info = MachineInfo {
            arch: (*arch).to_owned(),
            ..info("joiner")
        };
        assert_eq!(info.validate(), Err(InvalidInfo::Arch), "{arch:?}");
        let joiner = key();
        assert_eq!(
            state.apply(&commission(joiner.code(), NOW, NOW + LIFETIME)),
            Outcome::Applied
        );
        let node = 200 + NodeId::try_from(index).expect("index");
        let command = Command::Machine(MachineCommand::Admit {
            key: joiner,
            node,
            info,
            now: NOW,
        });
        assert_rejected_without_change(&mut state, &command);
    }
}

#[test]
fn marking_down_needs_a_known_machine_and_marking_a_down_machine_changes_nothing() {
    let (mut state, _, _) = founded();

    assert!(is_rejected(&state.apply(&mark_down(99))));
    assert_eq!(state.apply(&mark_down(FOUNDER)), Outcome::Applied);
    assert_eq!(
        state.machine(FOUNDER).map(|record| record.status),
        Some(MachineStatus::Down)
    );

    let before = encode_state(&state);
    assert_eq!(state.apply(&mark_down(FOUNDER)), Outcome::Applied);
    assert!(encode_state(&state) == before);
}

#[test]
fn a_command_names_its_code_or_node_in_logs() {
    let code = key().code();
    assert_eq!(
        commission(code, NOW, NOW + LIFETIME).to_string(),
        format!("commission join code {code}")
    );
    assert_eq!(admit(key(), 20, "joiner", NOW).to_string(), "admit node 20");
}

#[test]
fn one_voter_set_leaves_no_replaced_voters() {
    let (mut state, _, _) = founded();
    state.set_membership(vec![set(&[FOUNDER, 20, 21])], set(&[22]));

    assert_eq!(state.voters(), &set(&[FOUNDER, 20, 21]));
    assert_eq!(state.replaced_voters(), None);
    assert_eq!(state.learners(), &set(&[22]));
}

#[test]
fn two_voter_sets_mean_a_change_of_voters_is_half_done() {
    let (mut state, _, _) = founded();
    for (node, name) in [(20, "b"), (21, "c")] {
        join(&mut state, node, name);
    }

    state.set_membership(vec![set(&[FOUNDER]), set(&[FOUNDER, 20, 21])], set(&[]));

    assert_eq!(state.voters(), &set(&[FOUNDER, 20, 21]));
    assert_eq!(state.replaced_voters(), Some(&set(&[FOUNDER])));
    let status = state.status();
    assert_eq!(status.voters, vec![FOUNDER, 20, 21]);
    assert!(status.machines.iter().all(|line| line.voter));
    // The status says the change is under way, and when it is over.
    assert_eq!(status.replaced_voters, Some(vec![FOUNDER]));
    state.set_membership(vec![set(&[FOUNDER, 20, 21])], set(&[]));
    assert_eq!(state.status().replaced_voters, None);
}

#[test]
fn a_joining_machine_named_only_in_the_replaced_set_becomes_up() {
    let (mut state, _, _) = founded();
    join(&mut state, 20, "joiner");

    state.set_membership(vec![set(&[FOUNDER, 20]), set(&[FOUNDER])], set(&[]));

    assert_eq!(
        state.machine(20).map(|record| record.status),
        Some(MachineStatus::Up)
    );
    let line = state
        .status()
        .machines
        .into_iter()
        .find(|line| line.node == 20)
        .expect("line");
    assert!(!line.voter);
}

#[test]
fn a_down_machine_stays_down_while_it_is_still_a_voter() {
    let (mut state, _, _) = founded();
    assert_eq!(state.apply(&mark_down(FOUNDER)), Outcome::Applied);

    state.set_membership(vec![set(&[FOUNDER])], set(&[]));

    assert_eq!(
        state.machine(FOUNDER).map(|record| record.status),
        Some(MachineStatus::Down)
    );
}

#[test]
fn status_sorts_machines_by_name_then_node_and_voters_ascending() {
    let (mut state, _, _) = founded();
    for (node, name) in [(30, "alpha"), (25, "zulu"), (20, "alpha")] {
        join(&mut state, node, name);
    }

    state.set_membership(vec![set(&[30, FOUNDER, 25])], set(&[20]));
    let status = state.status();

    let order: Vec<(NodeId, &str)> = status
        .machines
        .iter()
        .map(|line| (line.node, line.name.as_str()))
        .collect();
    assert_eq!(
        order,
        vec![
            (20, "alpha"),
            (30, "alpha"),
            (FOUNDER, "founder"),
            (25, "zulu")
        ]
    );
    assert_eq!(status.voters, vec![FOUNDER, 25, 30]);
    let voters: Vec<NodeId> = status
        .machines
        .iter()
        .filter(|line| line.voter)
        .map(|line| line.node)
        .collect();
    assert_eq!(voters, vec![30, FOUNDER, 25]);
}

/// Every field of the status, as its `Debug` output shows it, holds no key material: no bytes of
/// the authority's key or certificate, and none of the fingerprints, digests and codes.
#[test]
fn status_has_no_key_material() {
    let (mut state, authority, operator) = founded();
    let joiner = join(&mut state, 20, "joiner");
    let waiting = key().code();
    assert_eq!(
        state.apply(&commission(waiting, NOW, NOW + LIFETIME)),
        Outcome::Applied
    );

    let shown = format!("{:?}", state.status());

    let message = proto::Authority::from(authority.clone());
    let certificate = message.certificate.into_option().unwrap_or_default().der;
    for bytes in [message.private_key, certificate] {
        // The end: the start of each is a DER header that every key and certificate shares.
        let end = &bytes[bytes.len() - 16..];
        let hex: String = end.iter().map(|byte| format!("{byte:02x}")).collect();
        let listed = format!("{end:?}");
        assert!(!shown.contains(&hex), "status shows {hex}");
        assert!(
            !shown.contains(listed.trim_matches(['[', ']'])),
            "status shows {listed}"
        );
    }

    let waiting_bare = waiting.to_string().replace('-', "");
    for secret in [
        &authority.certificate().fingerprint().to_string(),
        &operator.to_string(),
        &joiner.to_string(),
        &joiner.code().to_string(),
        &waiting.to_string(),
        &waiting_bare,
    ] {
        assert!(!secret.is_empty());
        assert!(!shown.contains(secret), "status shows {secret}");
    }

    assert!(shown.contains("joiner"));
}

mod apps;
mod consistency;
mod drain;
mod moves;
mod voters;

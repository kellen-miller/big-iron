use std::collections::BTreeSet;
use std::time::Duration;

use big_iron_identity::{
    Authority, Enrollment, EnrollmentId, EnrollmentKind, KeyDigest, PendingIdentity,
};

use super::{Claim, Command, MachineInfo, MachineStatus, NodeId, Outcome, State};

const FOUNDER: NodeId = 10;

fn info(name: &str) -> MachineInfo {
    MachineInfo {
        name: name.to_owned(),
        address: "192.0.2.1:7443".parse().expect("address"),
        arch: "aarch64".to_owned(),
    }
}

fn set(nodes: &[NodeId]) -> BTreeSet<NodeId> {
    nodes.iter().copied().collect()
}

fn found(authority: &Authority) -> Command {
    Command::Found {
        authority: authority.clone(),
        founder: FOUNDER,
        info: info("founder"),
    }
}

/// A state whose founder is already the only voter, as after the group's first membership entry.
fn founded() -> (State, Authority) {
    let authority = Authority::create().expect("authority");
    let mut state = State::default();
    state.set_membership(vec![set(&[FOUNDER])], BTreeSet::new());
    assert_eq!(state.apply(&found(&authority)), Outcome::Applied);
    (state, authority)
}

/// Issues a fresh enrollment of `kind` and returns its id.
fn issue(state: &mut State, authority: &Authority, kind: EnrollmentKind) -> EnrollmentId {
    let enrollment = Enrollment::create(
        kind,
        authority.certificate().fingerprint(),
        Vec::new(),
        Duration::from_secs(600),
    )
    .expect("enrollment");
    let command = Command::IssueEnrollment {
        id: enrollment.id,
        digest: enrollment.secret_digest(),
        kind,
        expires_at: enrollment.expires_at,
    };
    assert_eq!(state.apply(&command), Outcome::Applied);
    enrollment.id
}

fn key() -> KeyDigest {
    PendingIdentity::generate()
        .expect("key")
        .public_key()
        .digest()
}

fn machine_claim(node: NodeId, name: &str) -> Claim {
    Claim::Machine {
        node,
        info: info(name),
    }
}

fn redeem(id: EnrollmentId, key: KeyDigest, claim: Claim) -> Command {
    Command::RedeemEnrollment { id, key, claim }
}

fn is_rejected(outcome: &Outcome) -> bool {
    matches!(outcome, Outcome::Rejected { .. })
}

#[test]
fn found_stores_the_authority_and_registers_a_member_founder_as_up() {
    let (state, authority) = founded();

    assert_eq!(
        state.authority().map(Authority::certificate),
        Some(authority.certificate())
    );
    let founder = state.machine(FOUNDER).expect("founder");
    assert_eq!(founder.info, info("founder"));
    assert_eq!(founder.status, MachineStatus::Up);
}

#[test]
fn found_registers_a_founder_that_is_not_a_member_as_joining() {
    let authority = Authority::create().expect("authority");
    let mut state = State::default();

    assert_eq!(state.apply(&found(&authority)), Outcome::Applied);
    assert_eq!(
        state.machine(FOUNDER).map(|record| record.status),
        Some(MachineStatus::Joining)
    );
}

#[test]
fn a_second_found_is_rejected() {
    let (mut state, _) = founded();
    let other = Authority::create().expect("authority");
    let second = Command::Found {
        authority: other,
        founder: 11,
        info: info("second"),
    };

    assert!(is_rejected(&state.apply(&second)));
    assert!(state.machine(11).is_none());
}

#[test]
fn every_other_command_is_rejected_before_found() {
    let authority = Authority::create().expect("authority");
    let enrollment = Enrollment::create(
        EnrollmentKind::Machine,
        authority.certificate().fingerprint(),
        Vec::new(),
        Duration::from_secs(600),
    )
    .expect("enrollment");
    let mut state = State::default();
    let commands = [
        Command::IssueEnrollment {
            id: enrollment.id,
            digest: enrollment.secret_digest(),
            kind: EnrollmentKind::Machine,
            expires_at: enrollment.expires_at,
        },
        redeem(enrollment.id, key(), machine_claim(20, "joiner")),
        Command::MarkMachineDown { node: FOUNDER },
    ];

    for command in &commands {
        assert!(is_rejected(&state.apply(command)), "{command}");
    }

    assert!(state.enrollment(&enrollment.id).is_none());
    assert_eq!(state.machines().count(), 0);
}

#[test]
fn issuing_an_existing_id_again_is_rejected() {
    let (mut state, authority) = founded();
    let id = issue(&mut state, &authority, EnrollmentKind::Machine);
    let record = state.enrollment(&id).expect("record").clone();
    let again = Command::IssueEnrollment {
        id,
        digest: record.digest.clone(),
        kind: EnrollmentKind::Operator,
        expires_at: record.expires_at + 1,
    };

    assert!(is_rejected(&state.apply(&again)));
    assert_eq!(state.enrollment(&id), Some(&record));
}

#[test]
fn redeeming_an_unknown_id_is_rejected() {
    let (mut state, authority) = founded();
    let unknown = Enrollment::create(
        EnrollmentKind::Machine,
        authority.certificate().fingerprint(),
        Vec::new(),
        Duration::from_secs(600),
    )
    .expect("enrollment");

    let outcome = state.apply(&redeem(unknown.id, key(), machine_claim(20, "joiner")));

    assert!(is_rejected(&outcome));
    assert!(state.machine(20).is_none());
}

#[test]
fn a_claim_of_the_other_kind_is_rejected() {
    let (mut state, authority) = founded();
    let machine = issue(&mut state, &authority, EnrollmentKind::Machine);
    let operator = issue(&mut state, &authority, EnrollmentKind::Operator);
    let operator_claim = Claim::Operator {
        name: "alice".to_owned(),
    };

    assert!(is_rejected(&state.apply(&redeem(
        machine,
        key(),
        operator_claim
    ))));
    assert!(is_rejected(&state.apply(&redeem(
        operator,
        key(),
        machine_claim(20, "joiner")
    ))));
    assert!(state.machine(20).is_none());
    assert_eq!(state.enrollment(&machine).expect("record").redeemed, None);
    assert_eq!(state.enrollment(&operator).expect("record").redeemed, None);
}

#[test]
fn a_machine_redemption_registers_a_joining_machine_and_records_the_key_and_claim() {
    let (mut state, authority) = founded();
    let id = issue(&mut state, &authority, EnrollmentKind::Machine);
    let key = key();
    let claim = machine_claim(20, "joiner");

    assert_eq!(
        state.apply(&redeem(id, key, claim.clone())),
        Outcome::Applied
    );

    let joiner = state.machine(20).expect("joiner");
    assert_eq!(joiner.status, MachineStatus::Joining);
    assert_eq!(joiner.info, info("joiner"));
    let redemption = state
        .enrollment(&id)
        .and_then(|record| record.redeemed.as_ref())
        .expect("redemption");
    assert_eq!(redemption.key, key);
    assert_eq!(redemption.claim, claim);
}

#[test]
fn a_machine_that_is_already_a_member_is_registered_as_up() {
    let (mut state, authority) = founded();
    state.set_membership(vec![set(&[FOUNDER])], set(&[20]));
    let id = issue(&mut state, &authority, EnrollmentKind::Machine);

    assert_eq!(
        state.apply(&redeem(id, key(), machine_claim(20, "joiner"))),
        Outcome::Applied
    );
    assert_eq!(
        state.machine(20).map(|record| record.status),
        Some(MachineStatus::Up)
    );
}

#[test]
fn the_same_key_and_claim_redeem_twice_and_register_one_machine() {
    let (mut state, authority) = founded();
    let id = issue(&mut state, &authority, EnrollmentKind::Machine);
    let key = key();
    let command = redeem(id, key, machine_claim(20, "joiner"));

    assert_eq!(state.apply(&command), Outcome::Applied);
    let after_first = state.status();
    assert_eq!(state.apply(&command), Outcome::Applied);

    assert_eq!(state.status(), after_first);
    assert_eq!(state.machines().count(), 2);
}

#[test]
fn a_second_key_or_another_claim_is_rejected_once_redeemed() {
    let (mut state, authority) = founded();
    let id = issue(&mut state, &authority, EnrollmentKind::Machine);
    let first = key();
    assert_eq!(
        state.apply(&redeem(id, first, machine_claim(20, "joiner"))),
        Outcome::Applied
    );
    let redeemed = state.enrollment(&id).expect("record").clone();

    assert!(is_rejected(&state.apply(&redeem(
        id,
        key(),
        machine_claim(20, "joiner")
    ))));
    assert!(is_rejected(&state.apply(&redeem(
        id,
        first,
        machine_claim(21, "other")
    ))));
    assert!(is_rejected(&state.apply(&redeem(
        id,
        first,
        machine_claim(20, "renamed")
    ))));
    assert_eq!(state.enrollment(&id), Some(&redeemed));
    assert!(state.machine(21).is_none());
    assert_eq!(state.machine(20).expect("joiner").info, info("joiner"));
}

#[test]
fn a_node_id_that_was_ever_registered_cannot_be_claimed_again() {
    let (mut state, authority) = founded();
    let first = issue(&mut state, &authority, EnrollmentKind::Machine);
    assert_eq!(
        state.apply(&redeem(first, key(), machine_claim(20, "joiner"))),
        Outcome::Applied
    );
    assert_eq!(
        state.apply(&Command::MarkMachineDown { node: 20 }),
        Outcome::Applied
    );

    let second = issue(&mut state, &authority, EnrollmentKind::Machine);
    assert!(is_rejected(&state.apply(&redeem(
        second,
        key(),
        machine_claim(20, "reborn")
    ))));
    assert!(is_rejected(&state.apply(&redeem(
        second,
        key(),
        machine_claim(FOUNDER, "impostor")
    ))));
    assert_eq!(state.enrollment(&second).expect("record").redeemed, None);
    assert_eq!(
        state.machine(20).map(|record| record.status),
        Some(MachineStatus::Down)
    );
}

#[test]
fn an_operator_redemption_registers_no_machine() {
    let (mut state, authority) = founded();
    let id = issue(&mut state, &authority, EnrollmentKind::Operator);
    let claim = Claim::Operator {
        name: "alice".to_owned(),
    };

    assert_eq!(
        state.apply(&redeem(id, key(), claim.clone())),
        Outcome::Applied
    );
    assert_eq!(state.machines().count(), 1);
    assert_eq!(
        state
            .enrollment(&id)
            .and_then(|record| record.redeemed.as_ref())
            .map(|redemption| &redemption.claim),
        Some(&claim)
    );
}

#[test]
fn marking_down_needs_a_known_machine_that_is_not_already_down() {
    let (mut state, _) = founded();

    assert!(is_rejected(
        &state.apply(&Command::MarkMachineDown { node: 99 })
    ));
    assert_eq!(
        state.apply(&Command::MarkMachineDown { node: FOUNDER }),
        Outcome::Applied
    );
    assert_eq!(
        state.machine(FOUNDER).map(|record| record.status),
        Some(MachineStatus::Down)
    );
    assert!(is_rejected(
        &state.apply(&Command::MarkMachineDown { node: FOUNDER })
    ));
}

#[test]
fn one_voter_set_leaves_no_replaced_voters() {
    let (mut state, _) = founded();
    state.set_membership(vec![set(&[FOUNDER, 20, 21])], set(&[22]));

    assert_eq!(state.voters(), &set(&[FOUNDER, 20, 21]));
    assert_eq!(state.replaced_voters(), None);
    assert_eq!(state.learners(), &set(&[22]));
}

#[test]
fn two_voter_sets_mean_a_change_of_voters_is_half_done() {
    let (mut state, authority) = founded();
    for (node, name) in [(20, "b"), (21, "c")] {
        let id = issue(&mut state, &authority, EnrollmentKind::Machine);
        assert_eq!(
            state.apply(&redeem(id, key(), machine_claim(node, name))),
            Outcome::Applied
        );
    }

    state.set_membership(vec![set(&[FOUNDER]), set(&[FOUNDER, 20, 21])], set(&[]));

    assert_eq!(state.voters(), &set(&[FOUNDER, 20, 21]));
    assert_eq!(state.replaced_voters(), Some(&set(&[FOUNDER])));
    let status = state.status();
    assert_eq!(status.voters, vec![FOUNDER, 20, 21]);
    assert!(status.machines.iter().all(|line| line.voter));
}

#[test]
fn a_joining_machine_named_only_in_the_replaced_set_becomes_up() {
    let (mut state, authority) = founded();
    let id = issue(&mut state, &authority, EnrollmentKind::Machine);
    assert_eq!(
        state.apply(&redeem(id, key(), machine_claim(20, "joiner"))),
        Outcome::Applied
    );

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
    let (mut state, _) = founded();
    assert_eq!(
        state.apply(&Command::MarkMachineDown { node: FOUNDER }),
        Outcome::Applied
    );

    state.set_membership(vec![set(&[FOUNDER])], set(&[]));

    assert_eq!(
        state.machine(FOUNDER).map(|record| record.status),
        Some(MachineStatus::Down)
    );
}

#[test]
fn status_sorts_machines_by_name_then_node_and_voters_ascending() {
    let (mut state, authority) = founded();
    for (node, name) in [(30, "alpha"), (25, "zulu"), (20, "alpha")] {
        let id = issue(&mut state, &authority, EnrollmentKind::Machine);
        assert_eq!(
            state.apply(&redeem(id, key(), machine_claim(node, name))),
            Outcome::Applied
        );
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

#[test]
fn status_json_has_no_key_material() {
    let (mut state, authority) = founded();
    let enrollment = Enrollment::create(
        EnrollmentKind::Machine,
        authority.certificate().fingerprint(),
        Vec::new(),
        Duration::from_secs(600),
    )
    .expect("enrollment");
    let digest = enrollment.secret_digest();
    let key = key();
    let issued = Command::IssueEnrollment {
        id: enrollment.id,
        digest: digest.clone(),
        kind: EnrollmentKind::Machine,
        expires_at: enrollment.expires_at,
    };
    assert_eq!(state.apply(&issued), Outcome::Applied);
    assert_eq!(
        state.apply(&redeem(enrollment.id, key, machine_claim(20, "joiner"))),
        Outcome::Applied
    );

    let json = serde_json::to_string(&state.status()).expect("status json");

    let authority_json = serde_json::to_value(&authority).expect("authority json");
    let private_key = authority_json["key"].as_str().expect("private key text");
    let certificate = authority_json["certificate"]
        .as_str()
        .expect("certificate text");
    let secret_digest = serde_json::to_value(&digest).expect("digest json");
    let key_digest = serde_json::to_value(key).expect("key digest json");
    for secret in [
        private_key,
        certificate,
        secret_digest.as_str().expect("digest text"),
        key_digest.as_str().expect("key digest text"),
    ] {
        assert!(!secret.is_empty());
        assert!(!json.contains(secret), "status shows {secret}");
    }

    assert!(json.contains("joiner"));
}

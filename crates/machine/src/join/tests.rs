use big_iron_identity::{Authority, KeyDigest, PendingIdentity};
use big_iron_mainframe::{
    Claim, Command, MachineCommand, MachineInfo, NodeId, OperatorGrant, Outcome, State,
};

use super::{Decision, decide};

/// Seconds since the Unix epoch at which the commissions are issued.
const NOW: u64 = 1_800_000_000;
const EXPIRY: u64 = NOW + 900;

fn fresh_key() -> KeyDigest {
    PendingIdentity::generate()
        .expect("key")
        .public_key()
        .digest()
}

fn info(name: &str) -> MachineInfo {
    MachineInfo {
        name: name.to_owned(),
        address: "192.0.2.1:7443".parse().expect("address"),
        arch: "aarch64".to_owned(),
    }
}

fn machine(node: NodeId, name: &str) -> Claim {
    Claim::Machine {
        node,
        info: info(name),
    }
}

fn operator(name: &str) -> Claim {
    Claim::Operator {
        name: name.to_owned(),
    }
}

/// A founded mainframe whose first operator, `ada`, holds `operator_key`.
fn founded(operator_key: KeyDigest) -> State {
    let mut state = State::default();
    let found = Command::Found {
        authority: Authority::create().expect("authority"),
        founder: 1,
        info: info("founder"),
        operator: OperatorGrant {
            name: "ada".to_owned(),
            key: operator_key,
        },
    };
    assert_eq!(state.apply(&found), Outcome::Applied);
    state
}

fn commission(state: &mut State, key: &KeyDigest) {
    let command = Command::Machine(MachineCommand::Commission {
        code: key.code(),
        issued_at: NOW,
        expires_at: EXPIRY,
    });
    assert_eq!(state.apply(&command), Outcome::Applied);
}

#[test]
fn a_key_nobody_commissioned_waits() {
    let state = founded(fresh_key());
    assert_eq!(
        decide(&state, &fresh_key(), &machine(2, "two"), NOW),
        Decision::Wait
    );
}

#[test]
fn a_commissioned_key_is_admitted_until_the_second_it_expires() {
    let mut state = founded(fresh_key());
    let key = fresh_key();
    commission(&mut state, &key);
    let claim = machine(2, "two");
    assert_eq!(decide(&state, &key, &claim, NOW), Decision::Admit);
    assert_eq!(decide(&state, &key, &claim, EXPIRY - 1), Decision::Admit);
    assert_eq!(decide(&state, &key, &claim, EXPIRY), Decision::Wait);
    assert_eq!(decide(&state, &key, &claim, EXPIRY + 1), Decision::Wait);
}

#[test]
fn a_key_with_another_code_waits_while_a_code_is_commissioned() {
    let mut state = founded(fresh_key());
    commission(&mut state, &fresh_key());
    assert_eq!(
        decide(&state, &fresh_key(), &machine(2, "two"), NOW),
        Decision::Wait
    );
}

#[test]
fn an_admitted_key_is_issued_only_for_an_equal_claim() {
    let mut state = founded(fresh_key());
    let key = fresh_key();
    commission(&mut state, &key);
    let admit = Command::Machine(MachineCommand::Admit {
        key,
        node: 2,
        info: info("two"),
        now: NOW,
    });
    assert_eq!(state.apply(&admit), Outcome::Applied);

    // Long after the commission is used up and would have expired.
    let later = EXPIRY + 10_000;
    assert_eq!(
        decide(&state, &key, &machine(2, "two"), later),
        Decision::Issue
    );
    assert_eq!(
        decide(&state, &key, &machine(3, "two"), later),
        Decision::Refuse
    );
    assert_eq!(
        decide(&state, &key, &machine(2, "other"), later),
        Decision::Refuse
    );
    assert_eq!(
        decide(&state, &key, &operator("ada"), later),
        Decision::Refuse
    );
}

#[test]
fn an_operator_claim_for_a_key_that_is_not_admitted_is_refused() {
    let mut state = founded(fresh_key());
    let key = fresh_key();
    assert_eq!(
        decide(&state, &key, &operator("ada"), NOW),
        Decision::Refuse
    );
    commission(&mut state, &key);
    assert_eq!(
        decide(&state, &key, &operator("ada"), NOW),
        Decision::Refuse
    );
    assert_eq!(
        decide(&state, &key, &operator("bob"), NOW),
        Decision::Refuse
    );
}

#[test]
fn the_founding_operator_is_issued_only_under_its_name() {
    let key = fresh_key();
    let state = founded(key);
    assert_eq!(decide(&state, &key, &operator("ada"), NOW), Decision::Issue);
    assert_eq!(
        decide(&state, &key, &operator("bob"), NOW),
        Decision::Refuse
    );
    assert_eq!(
        decide(&state, &key, &machine(2, "two"), NOW),
        Decision::Refuse
    );
}

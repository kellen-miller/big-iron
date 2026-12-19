//! A mainframe of two machines with one app, as the tests of the rules build it: commands applied
//! to a state by hand, with no consensus.

use std::collections::BTreeSet;

use big_iron_identity::{Authority, KeyDigest, PendingIdentity};
use big_iron_mainframe::{
    AppCommand, AppName, Command, Component, MachineCommand, MachineInfo, NodeId, OperatorGrant,
    Outcome, State,
};

/// The machine a test is about, which founds the mainframe.
pub(crate) const THIS: NodeId = 1;
/// The other machine.
pub(crate) const OTHER: NodeId = 2;
/// The app every test runs.
pub(crate) const APP: &str = "counter";
const PORT: u16 = 8080;
/// Seconds since the Unix epoch at which the other machine is admitted.
pub(crate) const NOW: u64 = 1_800_000_000;

pub(crate) fn app() -> AppName {
    APP.parse().expect("an app name")
}

pub(crate) fn apply(state: &mut State, command: &Command) {
    assert_eq!(state.apply(command), Outcome::Applied, "{command}");
}

fn key() -> KeyDigest {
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

/// Deploys `component` as the app, for the first time or again.
pub(crate) fn deploy(state: &mut State, component: &[u8]) {
    let deploy = AppCommand::Deploy {
        name: app(),
        port: PORT,
        component: Component::new(component.to_vec()),
    };
    apply(state, &Command::App(deploy));
}

/// A mainframe of [`THIS`] machine and the [`OTHER`], both up, with `component` deployed as the
/// app and placed on `node`. The other machine is the voter and this one a non-voting member, so
/// this one can be drained.
pub(crate) fn placed_on(node: NodeId, component: &[u8]) -> State {
    let mut state = State::default();
    state.set_membership(vec![BTreeSet::from([OTHER])], BTreeSet::from([THIS]));
    let found = Command::Found {
        authority: Authority::create().expect("authority"),
        founder: THIS,
        info: info("this"),
        operator: OperatorGrant {
            name: "ada".to_owned(),
            key: key(),
        },
    };
    apply(&mut state, &found);
    let other = key();
    let commission = MachineCommand::Commission {
        code: other.code(),
        issued_at: NOW,
        expires_at: NOW + 900,
    };
    apply(&mut state, &Command::Machine(commission));
    let admit = MachineCommand::Admit {
        key: other,
        node: OTHER,
        info: info("other"),
        now: NOW,
    };
    apply(&mut state, &Command::Machine(admit));
    deploy(&mut state, component);
    apply(
        &mut state,
        &Command::App(AppCommand::Place { app: app(), node }),
    );
    state
}

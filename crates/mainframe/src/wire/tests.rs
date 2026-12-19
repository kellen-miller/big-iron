//! The mainframe's types to and from their protobuf messages. Messages print their bytes in full
//! with `{:?}`, and a state's message holds the authority's private key, so these tests compare
//! messages and encoded bytes with `==` and never format one.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::{SocketAddr, SocketAddrV6};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use big_iron_identity::{Authority, KeyDigest, PendingIdentity, Role};
use big_iron_proto::generated::bigiron::v1 as proto;
use buffa::{EnumValue, Message as _};
use proto::__buffa::oneof::command as command_kind;

use super::{WireError, WireFault};
use crate::api::{
    CommissionRequest, CommissionResponse, DecommissionRequest, DecommissionResponse,
    DeployRequest, JoinRequest, JoinResponse, Joined, MainframeStatus, Waiting,
};
use crate::app::{AppName, Component};
use crate::state::{
    AppCommand, AppFate, AppRecord, AppStatusLine, Claim, Command, DrainRecord, MachineCommand,
    MachineInfo, MachineRecord, MachineStatus, MoveFailure, NodeId, OperatorGrant, Outcome,
    RestartReason, State, Status,
};

mod commands;

const FOUNDER: NodeId = 1;
/// Seconds since the Unix epoch at which the generated commands happen.
const NOW: u64 = 1_800_000_000;
/// The node ids generated commands name: the founder, seven more, and one no machine ever has.
const NODES: [NodeId; 9] = [1, 2, 3, 4, 5, 6, 7, 8, 99];
const APPS: [&str; 3] = ["web", "api", "cache"];
/// Ports `apply` accepts and ports it rejects.
const PORTS: [u16; 7] = [0, 80, 1023, 1024, 7443, 8080, 9000];

/// Domain to message, through encoded bytes, and back to domain.
fn round_trip<T, M>(value: T) -> T
where
    M: buffa::Message + TryFrom<T>,
    <M as TryFrom<T>>::Error: fmt::Debug,
    T: TryFrom<M>,
    <T as TryFrom<M>>::Error: fmt::Debug,
{
    let bytes = M::try_from(value).expect("to a message").encode_to_vec();
    T::try_from(M::decode_from_slice(&bytes).expect("decode")).expect("from the message")
}

fn command_bytes(command: &Command) -> Vec<u8> {
    proto::Command::from(command.clone()).encode_to_vec()
}

fn state_bytes(state: &State) -> Vec<u8> {
    proto::State::from(state.clone()).encode_to_vec()
}

fn read_state(bytes: &[u8]) -> State {
    State::try_from(proto::State::decode_from_slice(bytes).expect("decode")).expect("state")
}

fn info(name: &str, address: &str) -> MachineInfo {
    MachineInfo {
        name: name.to_owned(),
        address: address.parse().expect("address"),
        arch: "aarch64".to_owned(),
    }
}

fn found(authority: &Authority) -> Command {
    Command::Found {
        authority: authority.clone(),
        founder: FOUNDER,
        info: info("founder", "192.0.2.1:7443"),
        operator: OperatorGrant {
            name: "ada".to_owned(),
            key: PendingIdentity::generate()
                .expect("key")
                .public_key()
                .digest(),
        },
    }
}

/// A founded mainframe whose founder is the only voter, so it is `Up`.
fn founded(authority: &Authority) -> State {
    let mut state = State::default();
    state.set_membership(vec![BTreeSet::from([FOUNDER])], BTreeSet::new());
    assert_eq!(state.apply(&found(authority)), Outcome::Applied);
    state
}

fn app(name: &str) -> AppName {
    name.parse().expect("app name")
}

/// Checks that `result` failed in `field`, and that its text names the field. Returns the fault.
/// The tests of the other wire modules use it too.
pub(crate) fn refused<T>(result: Result<T, WireError>, field: &str) -> WireFault {
    let Some(error) = result.err() else {
        panic!("{field}: converted, expected a refusal");
    };
    assert_eq!(error.field, field, "{error}");
    assert!(error.to_string().contains(field), "{error}");
    error.fault
}

/// A deterministic stream of numbers (xorshift64*), so a failing run replays from its seed.
struct Draws(u64);

impl Draws {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) % bound
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    fn pick<T: Clone>(&mut self, items: &[T]) -> T {
        let index = self.below(u64::try_from(items.len()).expect("length"));
        items[usize::try_from(index).expect("index")].clone()
    }

    fn key(&mut self) -> KeyDigest {
        let hex: String = (0..32)
            .map(|_| format!("{:02x}", self.below(256)))
            .collect();
        hex.parse().expect("digest")
    }

    fn nodes(&mut self) -> BTreeSet<NodeId> {
        NODES[..8]
            .iter()
            .copied()
            .filter(|_| self.chance(40))
            .collect()
    }

    /// Mostly details `apply` accepts; sometimes a name or CPU type it rejects.
    fn info(&mut self) -> MachineInfo {
        let long_name = "n".repeat(65);
        let names = [
            "alpha",
            "bravo-2",
            "charlie_3",
            "",
            long_name.as_str(),
            "no spaces",
        ];
        let addresses = ["192.0.2.9:7443", "[2001:db8::9]:7443", "[fe80::9%4]:7443"];
        let choices = if self.chance(80) { 3 } else { names.len() };
        MachineInfo {
            name: self.pick(&names[..choices]).to_owned(),
            address: self.pick(&addresses).parse().expect("address"),
            arch: self
                .pick(&["aarch64", "x86_64", "arch-with-a-dash"])
                .to_owned(),
        }
    }
}

/// One change to the state: a command, or a membership entry with its voter sets and learners.
enum Step {
    Apply(Command),
    Membership(Vec<BTreeSet<NodeId>>, BTreeSet<NodeId>),
}

fn draw_step(draws: &mut Draws, keys: &[KeyDigest]) -> Step {
    let command = match draws.below(7) {
        0 => Command::Machine(MachineCommand::Commission {
            code: draws.pick(keys).code(),
            issued_at: NOW + draws.below(100),
            expires_at: NOW + draws.below(1000),
        }),

        1 => Command::Machine(MachineCommand::Admit {
            key: draws.pick(keys),
            node: draws.pick(&NODES),
            info: draws.info(),
            now: NOW + draws.below(1000),
        }),

        2 => {
            let node = draws.pick(&NODES);
            Command::Machine(draws.pick(&[
                MachineCommand::MarkDown { node },
                MachineCommand::Drain { node },
                MachineCommand::FinishDrain { node },
            ]))
        }

        3 => {
            let length = if draws.chance(10) { 0 } else { draws.below(24) };
            let bytes = (0..length)
                .map(|_| draws.pick(&[0u8, 7, 0x61, 255]))
                .collect();
            Command::App(AppCommand::Deploy {
                name: app(draws.pick(&APPS)),
                port: draws.pick(&PORTS),
                component: Component::new(bytes),
            })
        }

        4 => Command::App(AppCommand::Place {
            app: app(draws.pick(&APPS)),
            node: draws.pick(&NODES),
        }),

        5 => Command::App(AppCommand::NoteRestart {
            app: app(draws.pick(&APPS)),
            incarnation: 1 + draws.below(3),
            reason: draws.pick(&[
                RestartReason::Trapped,
                RestartReason::OutOfMemory,
                RestartReason::Stuck,
            ]),
            at: NOW + draws.below(1000),
        }),

        _ => {
            // Sometimes a change of voters is half done, and sometimes the replaced set is empty.
            let mut sets = vec![draws.nodes()];
            if draws.chance(40) {
                sets.insert(0, draws.nodes());
            }

            return Step::Membership(sets, draws.nodes());
        }
    };
    Step::Apply(command)
}

/// Checks that the state's message reads back to a state that encodes to the same bytes, then
/// applies `step` to the state and to the one read back, and checks that both give the same
/// outcome and encode to the same bytes. A command is read back from its own message first.
fn check_step(state: &mut State, step: &Step) -> Option<Outcome> {
    let bytes = state_bytes(state);
    let mut restored = read_state(&bytes);
    assert!(
        state_bytes(&restored) == bytes,
        "the state reads back to other bytes"
    );

    let outcome = match step {
        Step::Apply(command) => {
            let message = proto::Command::decode_from_slice(&command_bytes(command));
            let read = Command::try_from(message.expect("decode")).expect("command");
            assert!(command_bytes(&read) == command_bytes(command), "{command}");
            let outcome = state.apply(command);
            assert_eq!(restored.apply(&read), outcome, "{command}");
            Some(outcome)
        }

        Step::Membership(sets, learners) => {
            state.set_membership(sets.clone(), learners.clone());
            restored.set_membership(sets.clone(), learners.clone());
            None
        }
    };
    assert!(
        state_bytes(&restored) == state_bytes(state),
        "the state read back changed differently"
    );
    outcome
}

#[test]
fn generated_states_and_commands_round_trip_and_apply_alike() {
    let mut applied = 0;
    let mut rejected = 0;
    let mut saw_placement = false;
    let mut saw_restart = false;
    let mut saw_half_done_change = false;
    let mut saw_down = false;
    let mut saw_drain = false;
    let mut saw_admitted_machine = false;
    for seed in 1..=12_u64 {
        let mut draws = Draws(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let keys: Vec<KeyDigest> = (0..4).map(|_| draws.key()).collect();
        let authority = Authority::create().expect("authority");
        let mut state = State::default();
        let mut steps = vec![Step::Apply(found(&authority))];
        steps.extend((0..60).map(|_| draw_step(&mut draws, &keys)));
        for step in &steps {
            match check_step(&mut state, step) {
                Some(Outcome::Applied) => applied += 1,
                Some(Outcome::Rejected { .. }) => rejected += 1,
                None => {}
            }

            saw_placement |= !state.placements.is_empty();
            saw_restart |= !state.restarts.is_empty();
            saw_half_done_change |= state.replaced_voters.is_some();
            saw_down |= state
                .machines()
                .any(|(_, r)| r.status == MachineStatus::Down);
            saw_drain |= state.machines().any(|(_, r)| r.drain.is_some());
            saw_admitted_machine |= state.machines.len() > 1;
        }
    }

    assert!(
        applied > 50 && rejected > 50,
        "{applied} applied, {rejected} rejected"
    );
    assert!(
        saw_placement
            && saw_restart
            && saw_half_done_change
            && saw_down
            && saw_drain
            && saw_admitted_machine
    );
}

#[test]
fn replaced_voters_keeps_set_and_empty_apart_from_absent() {
    let voters = BTreeSet::from([1, 2, 3]);
    let mut absent = State::default();
    absent.set_membership(vec![voters.clone()], BTreeSet::new());
    let mut empty = State::default();
    empty.set_membership(vec![BTreeSet::new(), voters], BTreeSet::new());

    assert!(state_bytes(&absent) != state_bytes(&empty));
    assert_eq!(read_state(&state_bytes(&absent)).replaced_voters(), None);
    assert_eq!(
        read_state(&state_bytes(&empty)).replaced_voters(),
        Some(&BTreeSet::new())
    );
}

#[test]
fn commands_apply_rejects_round_trip_unchanged() {
    let authority = Authority::create().expect("authority");
    let state = founded(&authority);
    let deploy = |port: u16, bytes: &[u8]| {
        Command::App(AppCommand::Deploy {
            name: app("web"),
            port,
            component: Component::new(bytes.to_vec()),
        })
    };
    let mut refounding = found(&authority);
    if let Command::Found { operator, .. } = &mut refounding {
        operator.name = "not an operator name".to_owned();
    }

    // `AppName` cannot hold a name outside its rule, so the over-long names are a machine's.
    let commands = [
        deploy(80, b"\0asm"),
        deploy(7443, b"\0asm"),
        deploy(8080, b""),
        Command::Machine(MachineCommand::MarkDown { node: 99 }),
        Command::App(AppCommand::Place {
            app: app("nowhere"),
            node: FOUNDER,
        }),
        Command::App(AppCommand::Place {
            app: app("web"),
            node: 99,
        }),
        Command::Machine(MachineCommand::Admit {
            key: Draws(7).key(),
            node: 2,
            info: MachineInfo {
                name: "n".repeat(65),
                address: "192.0.2.2:7443".parse().expect("address"),
                arch: "a".repeat(17),
            },
            now: NOW,
        }),
        Command::Machine(MachineCommand::Commission {
            code: Draws(8).key().code(),
            issued_at: NOW,
            expires_at: NOW,
        }),
        refounding,
    ];
    for command in &commands {
        let read = round_trip::<_, proto::Command>(command.clone());
        assert!(command_bytes(&read) == command_bytes(command), "{command}");
        let outcome = state.clone().apply(command);
        assert!(matches!(outcome, Outcome::Rejected { .. }), "{command}");
        assert_eq!(state.clone().apply(&read), outcome, "{command}");
    }

    let Command::Machine(MachineCommand::Admit { info, .. }) =
        round_trip::<_, proto::Command>(commands[6].clone())
    else {
        panic!("an admission reads back as an admission");
    };
    assert_eq!((info.name.len(), info.arch.len()), (65, 17));
}

#[test]
fn every_address_a_machine_info_holds_round_trips() {
    let scoped = SocketAddrV6::new("fe80::1".parse().expect("ip"), 7443, 0x000a_bcde, 3);
    let addresses = [
        SocketAddr::V6(scoped),
        "[::ffff:192.0.2.7]:7443".parse().expect("mapped"),
        "[2001:db8::7]:65535".parse().expect("v6"),
        "192.0.2.7:0".parse().expect("v4"),
    ];
    for address in addresses {
        let machine = MachineInfo {
            address,
            ..info("alpha", "192.0.2.1:7443")
        };
        assert_eq!(
            round_trip::<_, proto::MachineInfo>(machine.clone()),
            machine
        );
    }

    let back = round_trip::<_, proto::MachineInfo>(MachineInfo {
        address: SocketAddr::V6(scoped),
        ..info("alpha", "192.0.2.1:7443")
    });
    let SocketAddr::V6(back) = back.address else {
        panic!("an IPv6 address reads back as IPv6");
    };
    assert_eq!((back.flowinfo(), back.scope_id()), (0x000a_bcde, 3));
}

#[test]
fn state_parts_round_trip() {
    let machine = info("alpha", "[2001:db8::1]:7443");
    let busy = Some(MoveFailure::Busy);
    let drain = DrainRecord {
        apps: BTreeMap::from([
            (app("api"), AppFate::Staying { given_up: None }),
            (app("cache"), AppFate::Staying { given_up: busy }),
            (app("db"), AppFate::Left { given_up: None }),
            (app("queue"), AppFate::Left { given_up: busy }),
            (app("web"), AppFate::Moved { to: u64::MAX }),
        ]),
    };
    for (status, drain) in [
        (MachineStatus::Joining, None),
        (MachineStatus::Up, None),
        (MachineStatus::Down, None),
        (MachineStatus::Draining, Some(drain.clone())),
        (MachineStatus::Down, Some(drain)),
    ] {
        let record = MachineRecord {
            info: machine.clone(),
            status,
            drain,
        };
        assert_eq!(
            round_trip::<_, proto::MachineRecord>(record.clone()),
            record
        );
    }

    let claims = [
        Claim::Machine {
            node: u64::MAX,
            info: machine,
        },
        Claim::Operator {
            name: String::new(),
        },
    ];
    for claim in claims {
        assert_eq!(round_trip::<_, proto::Claim>(claim.clone()), claim);
    }

    let grant = OperatorGrant {
        name: "ada".to_owned(),
        key: Draws(3).key(),
    };
    assert_eq!(round_trip::<_, proto::OperatorGrant>(grant.clone()), grant);
    for record in [(0, Vec::new()), (u16::MAX, vec![0, 0x61, 0x73, 0x6d])] {
        let record = AppRecord {
            port: record.0,
            component: Component::new(record.1),
        };
        assert_eq!(round_trip::<_, proto::AppRecord>(record.clone()), record);
    }

    let outcomes = [
        Outcome::Applied,
        Outcome::Rejected {
            reason: "no".to_owned(),
        },
    ];
    for outcome in outcomes {
        assert_eq!(round_trip::<_, proto::Outcome>(outcome.clone()), outcome);
        assert_eq!(
            round_trip::<_, proto::DeployResponse>(outcome.clone()),
            outcome
        );
        for node in [None, Some(u64::MAX)] {
            let outcome = outcome.clone();
            let answer = DecommissionResponse { outcome, node };
            assert_eq!(
                round_trip::<_, proto::DecommissionResponse>(answer.clone()),
                answer
            );
        }
    }
}

#[test]
fn status_requests_and_answers_round_trip() {
    let authority = Authority::create().expect("authority");
    let mut state = founded(&authority);
    let component = Component::new(b"\0asm\x0d\0\x01\0".to_vec());
    let deploys = [
        Command::App(AppCommand::Deploy {
            name: app("web"),
            port: 8080,
            component: component.clone(),
        }),
        Command::App(AppCommand::Deploy {
            name: app("api"),
            port: 8081,
            component,
        }),
        Command::App(AppCommand::Place {
            app: app("web"),
            node: FOUNDER,
        }),
    ];
    for command in &deploys {
        assert_eq!(state.apply(command), Outcome::Applied, "{command}");
    }

    // A change of voters is under way while there is no leader.
    for (leader, replaced_voters) in [(Some("founder".to_owned()), None), (None, Some(vec![1, 2]))]
    {
        let status = MainframeStatus {
            status: Status {
                replaced_voters,
                ..state.status()
            },
            leader,
            authority: authority.certificate().fingerprint(),
            connected: true,
        };
        assert_eq!(
            round_trip::<_, proto::GetStatusResponse>(status.clone()),
            status
        );
    }

    let pending = PendingIdentity::generate().expect("key");
    let joined = Joined {
        certificate: authority
            .issue(&pending.public_key(), &Role::Machine { node: 2 })
            .expect("issue"),
        authority: authority.certificate().clone(),
    };
    let waiting = Waiting {
        code: pending.public_key().digest().code(),
    };
    for response in [
        JoinResponse::Joined(joined.clone()),
        JoinResponse::Waiting(waiting.clone()),
    ] {
        assert_eq!(
            round_trip::<_, proto::JoinResponse>(response.clone()),
            response
        );
    }

    assert_eq!(round_trip::<_, proto::Joined>(joined.clone()), joined);
    assert_eq!(round_trip::<_, proto::Waiting>(waiting.clone()), waiting);
    let request = JoinRequest {
        key: pending.public_key(),
        claim: Claim::Machine {
            node: 2,
            info: info("", "192.0.2.2:7443"),
        },
    };
    assert_eq!(
        round_trip::<_, proto::JoinRequest>(request.clone()),
        request
    );

    // Requests from outside are not validated here: the handlers do it.
    let commission = CommissionRequest {
        code: "not a code".to_owned(),
    };
    assert_eq!(
        round_trip::<_, proto::CommissionRequest>(commission.clone()),
        commission
    );
    let commissioned = CommissionResponse {
        outcome: Outcome::Applied,
        code: waiting.code,
        expires_at: NOW,
    };
    assert_eq!(
        round_trip::<_, proto::CommissionResponse>(commissioned.clone()),
        commissioned
    );
    let deploy = DeployRequest {
        name: "Not An App Name".to_owned(),
        port: 80,
        component: Component::new(Vec::new()),
    };
    assert_eq!(
        round_trip::<_, proto::DeployRequest>(deploy.clone()),
        deploy
    );
    let decommission = DecommissionRequest {
        name: String::new(),
    };
    assert_eq!(
        round_trip::<_, proto::DecommissionRequest>(decommission.clone()),
        decommission
    );
}

fn machine_info_message() -> proto::MachineInfo {
    proto::MachineInfo::from(info("alpha", "192.0.2.1:7443"))
}

fn record_with_status(status: EnumValue<proto::MachineStatus>) -> proto::MachineRecord {
    proto::MachineRecord {
        info: machine_info_message().into(),
        status,
        ..Default::default()
    }
}

fn deploy_message(name: &str, port: u32) -> proto::Command {
    proto::Command {
        kind: Some(command_kind::Kind::from(proto::DeployAppCommand {
            name: name.to_owned(),
            port,
            component: vec![1],
            ..Default::default()
        })),
        ..Default::default()
    }
}

/// A machine info message whose address has these raw fields.
fn info_at(ip: Vec<u8>, port: u32, flow_info: u32) -> proto::MachineInfo {
    proto::MachineInfo {
        address: proto::SocketAddress {
            ip,
            port,
            flow_info,
            ..Default::default()
        }
        .into(),
        ..machine_info_message()
    }
}

#[test]
fn unrepresentable_values_are_refused_by_field() {
    let unknown = record_with_status(EnumValue::Unknown(9));
    let zero = record_with_status(proto::MachineStatus::MACHINE_STATUS_UNSPECIFIED.into());
    assert_eq!(
        refused(MachineRecord::try_from(unknown), "MachineRecord.status"),
        WireFault::UnknownValue
    );
    assert_eq!(
        refused(MachineRecord::try_from(zero), "MachineRecord.status"),
        WireFault::Unspecified
    );
    assert_eq!(
        refused(
            Command::try_from(deploy_message("web", 65_536)),
            "DeployAppCommand.port"
        ),
        WireFault::TooLarge
    );
    assert_eq!(
        refused(
            Command::try_from(deploy_message("Web", 8080)),
            "DeployAppCommand.name"
        ),
        WireFault::NotAppName
    );

    let addresses = [
        (info_at(vec![192, 0, 2, 1, 9], 7443, 0), "SocketAddress.ip"),
        (info_at(vec![192, 0, 2, 1], 70_000, 0), "SocketAddress.port"),
        (
            info_at(vec![192, 0, 2, 1], 7443, 5),
            "SocketAddress.flow_info",
        ),
    ];
    let faults = [
        WireFault::AddressLength { actual: 5 },
        WireFault::TooLarge,
        WireFault::NotIpv6,
    ];
    for ((message, field), fault) in addresses.into_iter().zip(faults) {
        assert_eq!(refused(MachineInfo::try_from(message), field), fault);
    }

    let missing_address = proto::MachineInfo {
        address: None.into(),
        ..machine_info_message()
    };
    let missing = [
        refused(Command::try_from(proto::Command::default()), "Command.kind"),
        refused(Outcome::try_from(proto::Outcome::default()), "Outcome.kind"),
        refused(
            MachineInfo::try_from(missing_address),
            "MachineInfo.address",
        ),
        refused(
            Command::try_from(proto::Command {
                kind: Some(command_kind::Kind::from(proto::FoundCommand::default())),
                ..Default::default()
            }),
            "FoundCommand.authority",
        ),
        refused(
            MainframeStatus::try_from(proto::GetStatusResponse::default()),
            "GetStatusResponse.authority",
        ),
    ];
    assert!(missing.iter().all(|fault| *fault == WireFault::Missing));
}

#[test]
fn identity_fields_and_digests_are_refused_by_field() {
    let admit = proto::Command::from(Command::Machine(MachineCommand::Admit {
        key: Draws(5).key(),
        node: 2,
        info: info("alpha", "192.0.2.1:7443"),
        now: NOW,
    }));
    let mut short_key = admit;
    if let Some(command_kind::Kind::AdmitMachine(admit)) = &mut short_key.kind {
        admit.key = proto::KeyDigest {
            sha256: vec![0; 31],
            ..Default::default()
        }
        .into();
    }
    let fault = refused(Command::try_from(short_key), "AdmitMachineCommand.key");
    assert!(matches!(fault, WireFault::Identity(_)), "{fault}");

    let line = AppStatusLine {
        name: app("web"),
        port: 8080,
        placed_on: None,
        digest: "ZZ".repeat(32),
        last_restart: None,
        incarnation: None,
        moving: None,
        last_move: None,
    };
    assert_eq!(
        refused(proto::AppStatusLine::try_from(line), "AppStatusLine.digest"),
        WireFault::NotHex
    );
    let short_digest = proto::AppStatusLine {
        name: "web".to_owned(),
        digest: vec![0; 31],
        ..Default::default()
    };
    assert_eq!(
        refused(
            AppStatusLine::try_from(short_digest),
            "AppStatusLine.digest"
        ),
        WireFault::Length {
            expected: 32,
            actual: 31
        }
    );
}

#[test]
fn state_entries_out_of_order_are_refused() {
    let mut state = State::default();
    state.set_membership(vec![BTreeSet::from([1, 2])], BTreeSet::new());
    let mut message = proto::State::from(state);
    message.voters.reverse();
    assert_eq!(
        refused(State::try_from(message.clone()), "State.voters"),
        WireFault::NotAscending
    );

    message.voters = vec![1, 1];
    assert_eq!(
        refused(State::try_from(message.clone()), "State.voters"),
        WireFault::NotAscending
    );

    message.voters = vec![1];
    let placement = proto::PlacementEntry {
        app: "web".to_owned(),
        node: 1,
        ..Default::default()
    };
    message.placements = vec![placement.clone(), placement];
    assert_eq!(
        refused(State::try_from(message), "State.placements"),
        WireFault::NotAscending
    );
}

/// Whether `text` shows `bytes` as hex, base64 or Rust's list form.
fn shows_bytes(text: &str, bytes: &[u8]) -> bool {
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let listed = format!("{bytes:?}");
    let forms = [
        hex.clone(),
        hex.to_uppercase(),
        STANDARD.encode(bytes),
        URL_SAFE_NO_PAD.encode(bytes),
        listed.trim_matches(['[', ']']).to_owned(),
    ];
    forms.iter().any(|form| text.contains(form.as_str()))
}

#[test]
fn debug_of_found_and_a_founded_state_does_not_show_the_private_key() {
    let authority = Authority::create().expect("authority");
    let key = proto::Authority::from(authority.clone()).private_key;
    // The end of the key: its start is a PKCS#8 header that every key shares.
    let secret = &key[key.len() - 16..];
    assert!(
        shows_bytes(&format!("{secret:?}"), secret),
        "the check sees bytes"
    );
    let command = found(&authority);
    let state = founded(&authority);
    assert!(!shows_bytes(&format!("{command:?}"), secret));
    assert!(!shows_bytes(&format!("{state:?}"), secret));
}

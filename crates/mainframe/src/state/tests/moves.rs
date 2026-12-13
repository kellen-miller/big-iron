//! The rule for moves: how a move begins, how each of its ends changes the state, and what the
//! wire keeps of it.

use big_iron_proto::generated::bigiron::v1 as proto;
use buffa::{EnumValue, Message as _};

use super::apps::{deploy, incarnation_of, mainframe, name, place};
use super::{FOUNDER, NOW, assert_rejected_without_change, mark_down};
use crate::state::{
    Command, LastMove, LastMoveStatus, MOVES_AT_ONCE, Move, MoveCommand, MoveEnd, MoveFailure,
    MoveStatus, NodeId, Outcome, Placement, STALE_MOVE_ID, State,
};
use crate::wire::WireFault;
use crate::wire::encode_state;
use crate::wire::tests::refused;

/// The machine named `learner`: up, and not the founder.
const LEARNER: NodeId = 20;
/// A machine that is still joining.
const JOINER: NodeId = 21;
/// A machine marked down.
const GONE: NodeId = 22;
/// When the moves of these tests end.
const LATER: u64 = NOW + 5;
const FAILURES: [MoveFailure; 7] = [
    MoveFailure::Busy,
    MoveFailure::HoldsHandles,
    MoveFailure::Full,
    MoveFailure::NotMovable,
    MoveFailure::TargetFailed,
    MoveFailure::TimedOut,
    MoveFailure::Superseded,
];

/// A command that must be rejected, and the reason it must give.
struct Refusal {
    command: Command,
    reason: &'static str,
}

fn begin(id: u64, app: &str, to: NodeId) -> Command {
    Command::Move(MoveCommand::Begin {
        id,
        app: name(app),
        to,
        now: NOW,
    })
}

fn complete(app: &str, id: u64) -> Command {
    Command::Move(MoveCommand::Complete {
        app: name(app),
        id,
        frozen_millis: 1400,
        now: LATER,
    })
}

fn abort(app: &str, id: u64, reason: MoveFailure) -> Command {
    Command::Move(MoveCommand::Abort {
        app: name(app),
        id,
        reason,
        now: LATER,
    })
}

fn applied(state: &mut State, command: &Command) {
    assert_eq!(state.apply(command), Outcome::Applied, "{command}");
}

fn placement_of(state: &State, app: &str) -> Option<Placement> {
    state.placement(&name(app)).copied()
}

/// The mainframe of the apps tests with the apps `web` and `api` placed on the founder, and `idle`
/// deployed and not placed.
fn placed() -> State {
    let mut state = mainframe();
    for (app, port) in [("web", 8080), ("api", 8081), ("idle", 8082)] {
        applied(&mut state, &deploy(app, port, b"wasm"));
    }

    for app in ["web", "api"] {
        applied(&mut state, &place(app, FOUNDER));
    }

    state
}

/// [`placed`] with the move 1 of `web` to the learner begun.
fn moving() -> State {
    let mut state = placed();
    applied(&mut state, &begin(1, "web", LEARNER));
    state
}

fn read_back(state: &State) -> State {
    let bytes = proto::State::from(state.clone()).encode_to_vec();
    State::try_from(proto::State::decode_from_slice(&bytes).expect("decode")).expect("state")
}

#[test]
fn a_move_begins_with_the_next_id_and_leaves_the_placement_alone() {
    let mut state = placed();
    let before = placement_of(&state, "web");
    assert_eq!(state.next_move_id(), 1);
    assert_eq!(state.moves_in_progress(), 0);

    applied(&mut state, &begin(1, "web", LEARNER));

    assert_eq!(
        state.moving(&name("web")),
        Some(&Move {
            id: 1,
            to: LEARNER,
            started_at: NOW
        })
    );
    assert_eq!(state.next_move_id(), 2);
    assert_eq!(state.moves_in_progress(), 1);
    assert_eq!(MOVES_AT_ONCE, 1);
    assert_eq!(placement_of(&state, "web"), before);
    assert_eq!(state.last_move(&name("web")), None);
}

#[test]
fn a_move_that_cannot_begin_is_rejected_for_its_reason_and_changes_nothing() {
    let mut state = placed();
    let refusals = [
        Refusal {
            command: begin(2, "web", LEARNER),
            reason: STALE_MOVE_ID,
        },
        Refusal {
            command: begin(0, "web", LEARNER),
            reason: STALE_MOVE_ID,
        },
        Refusal {
            command: begin(1, "nowhere", LEARNER),
            reason: "no such app",
        },
        Refusal {
            command: begin(1, "idle", LEARNER),
            reason: "the app is not placed",
        },
        Refusal {
            command: begin(1, "web", FOUNDER),
            reason: "the app is already placed on this machine",
        },
        Refusal {
            command: begin(1, "web", JOINER),
            reason: "the machine is not up",
        },
        Refusal {
            command: begin(1, "web", GONE),
            reason: "the machine is not up",
        },
        Refusal {
            command: begin(1, "web", 99),
            reason: "the machine is not up",
        },
    ];

    for Refusal { command, reason } in refusals {
        let before = encode_state(&state);
        assert_eq!(
            state.apply(&command),
            Outcome::Rejected {
                reason: reason.to_owned()
            },
            "{command}"
        );
        assert!(
            encode_state(&state) == before,
            "{command} changed the state"
        );
    }
}

#[test]
fn a_stale_id_is_rejected_and_the_next_id_is_applied() {
    let mut state = placed();
    applied(&mut state, &begin(1, "web", LEARNER));
    applied(&mut state, &complete("web", 1));

    // A proposer that read the state before the first move still asks for move 1.
    assert_rejected_without_change(&mut state, &begin(1, "web", FOUNDER));
    assert_eq!(state.next_move_id(), 2);
    applied(&mut state, &begin(2, "web", FOUNDER));
    assert_eq!(state.next_move_id(), 3);
}

#[test]
fn only_one_move_runs_at_a_time_in_the_whole_mainframe() {
    let mut state = moving();

    assert_eq!(
        state.apply(&begin(2, "web", LEARNER)),
        Outcome::Rejected {
            reason: "the app already has a move in progress".to_owned()
        }
    );
    assert_eq!(
        state.apply(&begin(2, "api", LEARNER)),
        Outcome::Rejected {
            reason: "another move is in progress".to_owned()
        }
    );
    assert_eq!(state.moves_in_progress(), 1);
    assert_eq!(state.moving(&name("api")), None);

    // Once the move has ended, by either end, another app may move.
    for end in [complete("web", 1), abort("web", 1, MoveFailure::Busy)] {
        let mut state = moving();
        applied(&mut state, &end);
        applied(&mut state, &begin(2, "api", LEARNER));
        assert_eq!(state.moving(&name("api")).map(|moving| moving.id), Some(2));
    }
}

#[test]
fn completing_puts_the_unit_on_the_target_under_a_new_incarnation_that_carries_the_move() {
    let mut state = moving();
    let before = incarnation_of(&state, "web");
    assert_eq!(
        placement_of(&state, "web").map(|placed| placed.carried),
        Some(None)
    );

    applied(&mut state, &complete("web", 1));

    let placement = placement_of(&state, "web").expect("placed");
    assert_eq!(placement.node, LEARNER);
    assert!(placement.incarnation > before);
    assert_eq!(placement.carried, Some(1));
    assert_eq!(
        placement_of(&state, "api").map(|placed| placed.node),
        Some(FOUNDER)
    );
    assert_eq!(state.moving(&name("web")), None);
    assert_eq!(state.moves_in_progress(), 0);
    assert_eq!(
        state.last_move(&name("web")),
        Some(&LastMove {
            id: 1,
            from: FOUNDER,
            to: LEARNER,
            started_at: NOW,
            at: LATER,
            end: MoveEnd::Completed {
                frozen_millis: 1400
            },
        })
    );
}

#[test]
fn aborting_ends_the_move_and_leaves_the_placement_as_it_was() {
    for reason in FAILURES {
        let mut state = moving();
        let before = placement_of(&state, "web");

        applied(&mut state, &abort("web", 1, reason));

        assert_eq!(placement_of(&state, "web"), before);
        assert_eq!(state.moving(&name("web")), None);
        assert_eq!(
            state.last_move(&name("web")),
            Some(&LastMove {
                id: 1,
                from: FOUNDER,
                to: LEARNER,
                started_at: NOW,
                at: LATER,
                end: MoveEnd::Aborted(reason),
            })
        );
    }
}

#[test]
fn completing_or_aborting_with_the_wrong_id_or_app_is_rejected_and_changes_nothing() {
    let mut state = moving();

    for id in [0, 2] {
        assert_rejected_without_change(&mut state, &complete("web", id));
        assert_rejected_without_change(&mut state, &abort("web", id, MoveFailure::TimedOut));
    }

    assert_rejected_without_change(&mut state, &complete("api", 1));
    assert_rejected_without_change(&mut state, &abort("api", 1, MoveFailure::TimedOut));
    assert_rejected_without_change(&mut state, &complete("nowhere", 1));
    assert_eq!(state.moving(&name("web")).map(|moving| moving.id), Some(1));
}

#[test]
fn exactly_one_of_complete_and_abort_applies_to_a_begun_move() {
    let ends = [
        (complete("web", 1), abort("web", 1, MoveFailure::TimedOut)),
        (abort("web", 1, MoveFailure::TimedOut), complete("web", 1)),
    ];

    for (first, second) in ends {
        let mut state = moving();
        applied(&mut state, &first);

        let ended = encode_state(&state);
        assert_rejected_without_change(&mut state, &second);
        assert_rejected_without_change(&mut state, &first);
        assert!(encode_state(&state) == ended);
    }
}

#[test]
fn marking_the_target_down_ends_the_move_and_keeps_the_placement() {
    let mut state = moving();
    let before = placement_of(&state, "web");

    applied(&mut state, &mark_down(LEARNER));

    assert_eq!(state.moving(&name("web")), None);
    assert_eq!(placement_of(&state, "web"), before);
    assert_eq!(
        state.last_move(&name("web")),
        Some(&LastMove {
            id: 1,
            from: FOUNDER,
            to: LEARNER,
            started_at: NOW,
            at: NOW,
            end: MoveEnd::Aborted(MoveFailure::TargetFailed),
        })
    );
    // The mainframe may start another move, to a machine that is up.
    assert_eq!(state.next_move_id(), 2);
    assert_eq!(state.moves_in_progress(), 0);
}

#[test]
fn marking_the_source_down_ends_the_move_and_clears_the_placement() {
    let mut state = moving();

    applied(&mut state, &mark_down(FOUNDER));

    assert_eq!(state.moving(&name("web")), None);
    assert_eq!(placement_of(&state, "web"), None);
    assert_eq!(
        state.last_move(&name("web")),
        Some(&LastMove {
            id: 1,
            from: FOUNDER,
            to: LEARNER,
            started_at: NOW,
            at: NOW,
            end: MoveEnd::Aborted(MoveFailure::Superseded),
        })
    );
    assert_eq!(state.moves_in_progress(), 0);
}

#[test]
fn marking_an_unrelated_machine_down_leaves_the_move_alone() {
    let mut state = moving();

    applied(&mut state, &mark_down(JOINER));

    assert_eq!(state.moving(&name("web")).map(|moving| moving.id), Some(1));
    assert_eq!(state.last_move(&name("web")), None);
}

#[test]
fn deploying_during_a_move_ends_it_and_the_new_incarnation_carries_nothing() {
    let mut state = placed();
    applied(&mut state, &begin(1, "web", LEARNER));
    applied(&mut state, &complete("web", 1));
    applied(&mut state, &begin(2, "web", FOUNDER));
    let before = incarnation_of(&state, "web");
    assert_eq!(
        placement_of(&state, "web").and_then(|placed| placed.carried),
        Some(1)
    );

    applied(&mut state, &deploy("web", 8080, b"new wasm"));

    let placement = placement_of(&state, "web").expect("placed");
    assert_eq!(placement.node, LEARNER);
    assert!(placement.incarnation > before);
    assert_eq!(placement.carried, None);
    assert_eq!(state.moving(&name("web")), None);
    assert_eq!(state.last_move(&name("web")), None);
    assert_eq!(state.moves_in_progress(), 0);
    // The counter does not go back, so a proposer of the ended move cannot end another one.
    assert_eq!(state.next_move_id(), 3);
    assert_rejected_without_change(&mut state, &complete("web", 2));
}

#[test]
fn placing_a_unit_again_carries_no_move() {
    let mut state = placed();
    applied(&mut state, &begin(1, "web", LEARNER));
    applied(&mut state, &complete("web", 1));
    applied(&mut state, &mark_down(LEARNER));
    assert_eq!(placement_of(&state, "web"), None);

    applied(&mut state, &place("web", FOUNDER));

    assert_eq!(
        placement_of(&state, "web").map(|placed| placed.carried),
        Some(None)
    );
}

#[test]
fn the_status_shows_the_move_in_progress_the_last_move_and_the_incarnation() {
    let mut state = placed();
    applied(&mut state, &begin(1, "web", LEARNER));
    let status = state.status();
    let web = status
        .apps
        .iter()
        .find(|line| line.name == name("web"))
        .expect("web");

    assert_eq!(
        web.moving,
        Some(MoveStatus {
            id: 1,
            to: "learner".to_owned()
        })
    );
    assert_eq!(web.last_move, None);
    assert_eq!(web.incarnation, Some(incarnation_of(&state, "web")));

    applied(&mut state, &complete("web", 1));
    let status = state.status();
    let web = status
        .apps
        .iter()
        .find(|line| line.name == name("web"))
        .expect("web");

    assert_eq!(web.moving, None);
    assert_eq!(
        web.last_move,
        Some(LastMoveStatus {
            id: 1,
            from: "founder".to_owned(),
            to: "learner".to_owned(),
            started_at: NOW,
            at: LATER,
            end: MoveEnd::Completed {
                frozen_millis: 1400
            },
        })
    );
    assert_eq!(web.incarnation, Some(incarnation_of(&state, "web")));
    let idle = status
        .apps
        .iter()
        .find(|line| line.name == name("idle"))
        .expect("idle");
    assert_eq!(
        (idle.incarnation, &idle.moving, &idle.last_move),
        (None, &None, &None)
    );
}

#[test]
fn a_state_with_a_move_in_progress_survives_a_snapshot() {
    let mut state = placed();
    applied(&mut state, &begin(1, "web", LEARNER));
    applied(&mut state, &complete("web", 1));
    applied(&mut state, &begin(2, "web", FOUNDER));

    let read = read_back(&state);

    assert!(encode_state(&read) == encode_state(&state));
    assert_eq!(read.moving(&name("web")), state.moving(&name("web")));
    assert_eq!(read.last_move(&name("web")), state.last_move(&name("web")));
    assert_eq!(read.next_move_id(), 3);
    assert_eq!(
        placement_of(&read, "web").and_then(|placed| placed.carried),
        Some(1)
    );
}

#[test]
fn a_state_with_each_way_a_move_ended_survives_a_snapshot() {
    let ends = FAILURES
        .map(|reason| abort("web", 1, reason))
        .into_iter()
        .chain([complete("web", 1)]);

    for end in ends {
        let mut state = moving();
        applied(&mut state, &end);

        let read = read_back(&state);

        assert!(encode_state(&read) == encode_state(&state), "{end}");
        assert_eq!(
            read.last_move(&name("web")),
            state.last_move(&name("web")),
            "{end}"
        );
        assert!(read.last_move(&name("web")).is_some(), "{end}");
    }
}

#[test]
fn the_three_commands_survive_the_wire_and_apply_alike() {
    let commands = [
        begin(1, "web", LEARNER),
        complete("web", 1),
        begin(2, "api", LEARNER),
        abort("api", 2, MoveFailure::HoldsHandles),
    ];
    let mut state = placed();
    let mut read = state.clone();

    for command in commands {
        let bytes = proto::Command::from(command.clone()).encode_to_vec();
        let message = proto::Command::decode_from_slice(&bytes).expect("decode");
        let from_wire = Command::try_from(message).expect("command");

        assert_eq!(state.apply(&command), Outcome::Applied, "{command}");
        assert_eq!(read.apply(&from_wire), Outcome::Applied, "{from_wire}");
        assert!(encode_state(&read) == encode_state(&state), "{command}");
    }
}

#[test]
fn a_move_failure_that_is_unspecified_or_unknown_is_refused() {
    for value in [
        EnumValue::Known(proto::MoveFailure::MOVE_FAILURE_UNSPECIFIED),
        EnumValue::Unknown(99),
    ] {
        let message = proto::AbortMoveCommand {
            app: "web".to_owned(),
            id: 1,
            reason: value,
            ..Default::default()
        };
        let command = proto::Command {
            kind: Some(message.into()),
            ..Default::default()
        };
        let fault = refused(Command::try_from(command), "AbortMoveCommand.reason");

        assert!(
            matches!(fault, WireFault::Unspecified | WireFault::UnknownValue),
            "{fault}"
        );
    }
}

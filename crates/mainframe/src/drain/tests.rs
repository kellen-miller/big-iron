use std::collections::BTreeSet;

use super::decide;
use crate::app::{AppName, Component};
use crate::membership::tests::{LEADER, mainframe, mark_down};
use crate::state::{
    AppCommand, Command, MachineCommand, MoveCommand, MoveFailure, NodeId, Outcome, State,
};

/// The machine that drains.
const DRAINED: NodeId = 2;
/// The machine that has the one unit `zulu` and so is not the one placement chooses.
const BUSIER: NodeId = LEADER;
/// The machine placement chooses for a unit: the other one, with no unit.
const TARGET: NodeId = 3;
/// Every machine of a case, all voters unless the case says otherwise.
const MACHINES: [NodeId; 3] = [LEADER, DRAINED, TARGET];
/// Seconds since the Unix epoch at which the moves of a case begin and end, and the policy is
/// asked. The policy compares it with nothing.
const NOW: u64 = 1_800_000_100;

/// What the policy is expected to propose for [`DRAINED`].
enum Expected {
    Nothing,
    /// A move of this app to [`TARGET`].
    Moves(&'static str),
    MarkDown,
}

/// A move of a unit of the drained machine that was given up: the app and why.
type GivenUp = (&'static str, MoveFailure);

/// One situation of a drain and what the policy proposes in it.
struct Case {
    name: &'static str,
    /// The voters; the other machines are members that do not vote.
    voters: &'static [NodeId],
    /// The apps placed on the drained machine when the drain begins.
    units: &'static [&'static str],
    /// Moves given up before the drain began, in order.
    before: &'static [GivenUp],
    /// Whether the drain began.
    draining: bool,
    /// Moves given up after it began, in order.
    during: &'static [GivenUp],
    /// The other machines marked down.
    gone: &'static [NodeId],
    overdue: bool,
    /// The apps the leader says are resting.
    resting: &'static [&'static str],
    expected: Expected,
}

impl Case {
    /// A drain of `units` in which nothing has happened yet and nothing is wrong.
    fn drain(name: &'static str, units: &'static [&'static str], expected: Expected) -> Case {
        Case {
            name,
            voters: &MACHINES,
            units,
            before: &[],
            draining: true,
            during: &[],
            gone: &[],
            overdue: false,
            resting: &[],
            expected,
        }
    }

    /// [`Case::drain`] after the moves of `during` were given up.
    fn after(
        name: &'static str,
        units: &'static [&'static str],
        during: &'static [GivenUp],
        expected: Expected,
    ) -> Case {
        Case {
            during,
            ..Case::drain(name, units, expected)
        }
    }
}

fn name(text: &str) -> AppName {
    text.parse().expect("app name")
}

fn apply(state: &mut State, command: &Command) {
    assert_eq!(state.apply(command), Outcome::Applied, "{command}");
}

/// Begins the next move of `app` to `to` and leaves it in progress.
fn begin(state: &mut State, app: &str, to: NodeId) {
    let begin = MoveCommand::Begin {
        id: state.next_move_id(),
        app: name(app),
        to,
        now: NOW,
    };
    apply(state, &Command::Move(begin));
}

/// Gives up the move in progress of `app` for `failure`.
fn abort(state: &mut State, app: &str, failure: MoveFailure) {
    let abort = MoveCommand::Abort {
        app: name(app),
        id: state.last_move_id(),
        reason: failure,
        now: NOW,
    };
    apply(state, &Command::Move(abort));
}

/// Begins a move of `app` to [`BUSIER`] and gives it up for `failure`.
fn give_up(state: &mut State, (app, failure): GivenUp) {
    begin(state, app, BUSIER);
    abort(state, app, failure);
}

/// The state of `case`: three machines up, `zulu` on [`BUSIER`], and the units of the case on
/// [`DRAINED`].
fn state_of(case: &Case) -> State {
    let learners: Vec<NodeId> = MACHINES
        .into_iter()
        .filter(|node| !case.voters.contains(node))
        .collect();
    let mut state = mainframe(case.voters, &learners, &[]);
    for (port, app) in (8080..).zip(case.units.iter().chain(&["zulu"])) {
        let deploy = AppCommand::Deploy {
            name: name(app),
            port,
            component: Component::new(b"wasm".to_vec()),
        };
        apply(&mut state, &Command::App(deploy));
        let node = if *app == "zulu" { BUSIER } else { DRAINED };
        let place = AppCommand::Place {
            app: name(app),
            node,
        };
        apply(&mut state, &Command::App(place));
    }

    for moved in case.before {
        give_up(&mut state, *moved);
    }

    if case.draining {
        let drain = MachineCommand::Drain { node: DRAINED };
        apply(&mut state, &Command::Machine(drain));
    }

    for moved in case.during {
        give_up(&mut state, *moved);
    }

    for node in case.gone {
        mark_down(&mut state, *node);
    }

    state
}

/// What the policy proposes in `state`, as debug text: `Command` has no equality, and its debug
/// text shows every field.
fn decided(state: &State, overdue: bool, resting: &[&str]) -> String {
    let overdue = BTreeSet::from_iter(overdue.then_some(DRAINED));
    let resting = resting.iter().map(|app| name(app)).collect();
    format!("{:?}", decide(state, &overdue, &resting, NOW))
}

/// What `expected` is in `state`, as [`decided`] writes it.
fn expected_in(state: &State, expected: &Expected) -> String {
    let commands = match expected {
        Expected::Nothing => Vec::new(),
        Expected::MarkDown => vec![Command::Machine(MachineCommand::MarkDown { node: DRAINED })],
        Expected::Moves(app) => vec![Command::Move(MoveCommand::Begin {
            id: state.next_move_id(),
            app: name(app),
            to: TARGET,
            now: NOW,
        })],
    };
    format!("{commands:?}")
}

#[test]
fn the_policy_proposes_what_each_situation_of_a_drain_calls_for() {
    let cases = [
        Case::drain("a unit moves", &["alpha"], Expected::Moves("alpha")),
        Case::drain(
            "the first unit by name moves first",
            &["alpha", "bravo"],
            Expected::Moves("alpha"),
        ),
        Case::after(
            "a busy unit is tried again",
            &["alpha"],
            &[("alpha", MoveFailure::Busy)],
            Expected::Moves("alpha"),
        ),
        Case::after(
            "a unit whose move was given up because its target failed is tried again",
            &["alpha"],
            &[("alpha", MoveFailure::TargetFailed)],
            Expected::Moves("alpha"),
        ),
        Case::after(
            "a unit whose move timed out is tried again",
            &["alpha"],
            &[("alpha", MoveFailure::TimedOut)],
            Expected::Moves("alpha"),
        ),
        Case {
            resting: &["alpha"],
            ..Case::after(
                "a resting unit is left alone for a moment",
                &["alpha"],
                &[("alpha", MoveFailure::TargetFailed)],
                Expected::Nothing,
            )
        },
        Case {
            resting: &["alpha"],
            ..Case::after(
                "a resting unit does not keep the others from being tried",
                &["alpha", "bravo"],
                &[("alpha", MoveFailure::TargetFailed)],
                Expected::Moves("bravo"),
            )
        },
        Case {
            resting: &["bravo"],
            ..Case::after(
                "waiting to try a unit again is not giving up on it",
                &["alpha", "bravo"],
                &[
                    ("alpha", MoveFailure::HoldsHandles),
                    ("bravo", MoveFailure::Busy),
                ],
                Expected::Nothing,
            )
        },
        Case::after(
            "a busy unit does not keep the others from being tried",
            &["alpha", "bravo"],
            &[("alpha", MoveFailure::Busy)],
            Expected::Moves("bravo"),
        ),
        Case::after(
            "a unit that holds handles is skipped",
            &["alpha", "bravo"],
            &[("alpha", MoveFailure::HoldsHandles)],
            Expected::Moves("bravo"),
        ),
        Case::after(
            "a unit that is full is skipped",
            &["alpha", "bravo"],
            &[("alpha", MoveFailure::Full)],
            Expected::Moves("bravo"),
        ),
        Case::after(
            "a unit that is not movable is skipped",
            &["alpha", "bravo"],
            &[("alpha", MoveFailure::NotMovable)],
            Expected::Moves("bravo"),
        ),
        Case::after(
            "the machine is marked down when only units that cannot be captured are left",
            &["alpha", "bravo"],
            &[
                ("alpha", MoveFailure::HoldsHandles),
                ("bravo", MoveFailure::NotMovable),
            ],
            Expected::MarkDown,
        ),
        Case {
            gone: &[TARGET],
            ..Case::after(
                "a voter with only units that cannot be captured is kept while its loss leaves no majority",
                &["alpha"],
                &[("alpha", MoveFailure::HoldsHandles)],
                Expected::Nothing,
            )
        },
        Case::after(
            "a unit that cannot be captured is not given up on while a busy one is left",
            &["alpha", "bravo"],
            &[
                ("alpha", MoveFailure::HoldsHandles),
                ("bravo", MoveFailure::Busy),
            ],
            Expected::Moves("bravo"),
        ),
        Case {
            before: &[("alpha", MoveFailure::Busy)],
            ..Case::drain(
                "a unit given up as busy before the drain began is still tried",
                &["alpha"],
                Expected::Moves("alpha"),
            )
        },
        Case {
            before: &[("alpha", MoveFailure::HoldsHandles)],
            ..Case::drain(
                "a unit given up as uncapturable before the drain began is still tried",
                &["alpha"],
                Expected::Moves("alpha"),
            )
        },
        Case {
            overdue: true,
            ..Case::drain(
                "an overdue drain marks the machine down with units that could be moved",
                &["alpha"],
                Expected::MarkDown,
            )
        },
        Case {
            overdue: true,
            gone: &[TARGET],
            ..Case::drain(
                "an overdue drain keeps a voter whose loss leaves no majority",
                &["alpha"],
                Expected::Nothing,
            )
        },
        Case {
            overdue: true,
            ..Case::drain(
                "an overdue drain marks down a machine that holds nothing",
                &[],
                Expected::MarkDown,
            )
        },
        Case {
            voters: &[LEADER],
            gone: &[BUSIER, TARGET],
            ..Case::drain(
                "a drain with no other machine up marks the machine down",
                &["alpha"],
                Expected::MarkDown,
            )
        },
        Case {
            gone: &[BUSIER, TARGET],
            ..Case::drain(
                "a drain with no other machine up keeps a voter whose loss leaves no majority",
                &["alpha"],
                Expected::Nothing,
            )
        },
        Case::drain(
            "a machine that holds nothing finishes the drain itself",
            &[],
            Expected::Nothing,
        ),
        Case {
            draining: false,
            ..Case::drain(
                "nothing for a machine that is not draining",
                &["alpha"],
                Expected::Nothing,
            )
        },
    ];

    for case in cases {
        let state = state_of(&case);
        assert_eq!(
            decided(&state, case.overdue, case.resting),
            expected_in(&state, &case.expected),
            "{}",
            case.name
        );
    }
}

/// A move held open during a drain of `units`: of `app`, from where it is placed to `to`.
struct HeldOpen {
    name: &'static str,
    units: &'static [&'static str],
    app: &'static str,
    to: NodeId,
    /// The unit moved once that move is given up.
    next: &'static str,
}

#[test]
fn no_move_begins_while_one_is_in_progress_and_the_next_begins_when_it_ends() {
    let held = [
        HeldOpen {
            name: "the drained machine's own unit is moving",
            units: &["alpha", "bravo"],
            app: "alpha",
            to: TARGET,
            next: "bravo",
        },
        HeldOpen {
            name: "another app is moving between other machines",
            units: &["alpha"],
            app: "zulu",
            to: TARGET,
            next: "alpha",
        },
    ];
    for HeldOpen {
        name,
        units,
        app,
        to,
        next,
    } in held
    {
        let mut state = state_of(&Case::drain(name, units, Expected::Nothing));
        begin(&mut state, app, to);
        assert_eq!(
            decided(&state, false, &[]),
            expected_in(&state, &Expected::Nothing),
            "{name}"
        );
        // An overdue drain is still ended.
        assert_eq!(
            decided(&state, true, &[]),
            expected_in(&state, &Expected::MarkDown),
            "{name}"
        );

        abort(&mut state, app, MoveFailure::Busy);
        assert_eq!(
            decided(&state, false, &[]),
            expected_in(&state, &Expected::Moves(next)),
            "{name}"
        );
    }
}

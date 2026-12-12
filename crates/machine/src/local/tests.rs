//! The rule's table, and the reconciler with real units and no machines: states are published by
//! hand, in the orders that machines can produce.

mod reconciler;

use super::*;

const THIS: NodeId = 1;
const OTHER: NodeId = 2;
const THIRD: NodeId = 3;
const UNLOAD: Step = Step::Retire {
    unload: true,
    drop_held: false,
};
const DROP: Step = Step::Retire {
    unload: false,
    drop_held: true,
};

/// One situation of one app on this machine (node 1) and what the rule makes of it.
struct Case {
    name: &'static str,
    placement: Option<Placement>,
    moving: Option<Move>,
    running: Option<Running>,
    held: Option<Held>,
    expected: Step,
}

fn placed(node: NodeId, incarnation: u64, carried: Option<u64>) -> Option<Placement> {
    Some(Placement {
        node,
        incarnation,
        carried,
    })
}

fn moving(id: u64, to: NodeId) -> Option<Move> {
    Some(Move {
        id,
        to,
        started_at: 0,
    })
}

fn running(incarnation: u64, frozen_for: Option<u64>) -> Option<Running> {
    Some(Running {
        incarnation,
        frozen_for,
    })
}

fn held(move_id: u64) -> Option<Held> {
    Some(Held { move_id })
}

fn case(
    name: &'static str,
    (placement, moving): (Option<Placement>, Option<Move>),
    (running, held): (Option<Running>, Option<Held>),
    expected: Step,
) -> Case {
    Case {
        name,
        placement,
        moving,
        running,
        held,
        expected,
    }
}

#[test]
fn the_rule_decides_from_the_latest_state_and_the_units_alone() {
    let cases = [
        case(
            "a fresh placement loads",
            (placed(THIS, 1, None), None),
            (None, None),
            Step::Load,
        ),
        case(
            "the unit of the placement's incarnation stays",
            (placed(THIS, 1, None), None),
            (running(1, None), None),
            Step::Keep,
        ),
        case(
            "a redeploy, the same node under a new incarnation, reloads",
            (placed(THIS, 2, None), None),
            (running(1, None), None),
            Step::Load,
        ),
        case(
            "a placement that moved away unloads",
            (placed(OTHER, 2, Some(1)), None),
            (running(1, None), None),
            UNLOAD,
        ),
        case(
            "an app that is gone unloads",
            (None, None),
            (running(1, None), None),
            UNLOAD,
        ),
        case(
            "an app that is gone and has nothing here has nothing to do",
            (None, None),
            (None, None),
            Step::Keep,
        ),
        case(
            "a frozen source resumes when its move is gone",
            (placed(THIS, 1, None), None),
            (running(1, Some(3)), None),
            Step::Resume,
        ),
        case(
            "a frozen source stays frozen while its move is in progress",
            (placed(THIS, 1, None), moving(3, OTHER)),
            (running(1, Some(3)), None),
            Step::Keep,
        ),
        case(
            "a frozen source resumes when another move is in progress",
            (placed(THIS, 1, None), moving(4, OTHER)),
            (running(1, Some(3)), None),
            Step::Resume,
        ),
        case(
            "a frozen source unloads when the placement left",
            (placed(OTHER, 2, Some(3)), None),
            (running(1, Some(3)), None),
            UNLOAD,
        ),
        case(
            "a target keeps its held unit while the move is in progress",
            (placed(OTHER, 1, None), moving(3, THIS)),
            (None, held(3)),
            Step::Keep,
        ),
        case(
            "a target adopts its held unit when the placement carries the move",
            (placed(THIS, 2, Some(3)), None),
            (None, held(3)),
            Step::Adopt,
        ),
        case(
            "a target drops its held unit when the move is gone",
            (placed(OTHER, 1, None), None),
            (None, held(3)),
            DROP,
        ),
        case(
            "a target drops its held unit when the move in progress is another's",
            (placed(OTHER, 1, None), moving(4, THIS)),
            (None, held(3)),
            DROP,
        ),
        case(
            "a target drops its held unit when the move goes to another machine",
            (placed(OTHER, 1, None), moving(3, THIRD)),
            (None, held(3)),
            DROP,
        ),
        case(
            "an app that is gone drops its held unit",
            (None, None),
            (None, held(3)),
            DROP,
        ),
        case(
            "B adopts a unit when its move to B completed and B's move to C began",
            (placed(THIS, 2, Some(1)), moving(2, THIRD)),
            (None, held(1)),
            Step::Adopt,
        ),
        case(
            "B is then the source of the move that began",
            (placed(THIS, 2, Some(1)), moving(2, THIRD)),
            (running(2, None), None),
            Step::Keep,
        ),
        case(
            "a move there and back adopts the returning snapshot, not the stale frozen unit",
            (placed(THIS, 3, Some(2)), None),
            (running(1, Some(1)), held(2)),
            Step::Adopt,
        ),
        case(
            "a held unit of an older move does not serve a newer one",
            (placed(THIS, 5, Some(4)), None),
            (None, held(2)),
            Step::Load,
        ),
        case(
            "a held unit does not serve a placement that carried nothing",
            (placed(THIS, 2, None), None),
            (None, held(2)),
            Step::Load,
        ),
        case(
            "a placement that carries a move with no unit held loads",
            (placed(THIS, 2, Some(1)), None),
            (None, None),
            Step::Load,
        ),
    ];
    for case in cases {
        let step = decide(
            THIS,
            case.placement.as_ref(),
            case.moving.as_ref(),
            case.running.as_ref(),
            case.held.as_ref(),
        );
        assert_eq!(step, case.expected, "{}", case.name);
    }
}

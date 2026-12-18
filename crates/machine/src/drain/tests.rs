//! When the state shows a machine's drain empty, which is when the machine closes its ports.

use big_iron_mainframe::{Command, MachineCommand, MoveCommand};

use super::{Progress, progress};
use crate::join::unix_now;
use crate::two_machines::{OTHER, THIS, app, apply, placed_on};

#[test]
fn a_machine_is_empty_only_while_it_drains_with_no_unit_and_no_move() {
    let mut state = placed_on(THIS, b"a component");
    assert_eq!(progress(&state, THIS), Progress::NotDraining);

    apply(
        &mut state,
        &Command::Machine(MachineCommand::Drain { node: THIS }),
    );
    assert_eq!(progress(&state, THIS), Progress::Holding);
    // The other machine is not draining, and holds the unit's next place, not a unit.
    assert_eq!(progress(&state, OTHER), Progress::NotDraining);

    let begin = MoveCommand::Begin {
        id: 1,
        app: app(),
        to: OTHER,
        now: unix_now(),
    };
    apply(&mut state, &Command::Move(begin));
    assert_eq!(progress(&state, THIS), Progress::Holding);

    let complete = MoveCommand::Complete {
        app: app(),
        id: 1,
        frozen_millis: 10,
        now: unix_now(),
    };
    apply(&mut state, &Command::Move(complete));
    assert_eq!(progress(&state, THIS), Progress::Empty);

    apply(
        &mut state,
        &Command::Machine(MachineCommand::FinishDrain { node: THIS }),
    );
    assert_eq!(progress(&state, THIS), Progress::NotDraining);
}

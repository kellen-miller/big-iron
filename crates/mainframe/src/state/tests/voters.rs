//! A drain keeps a voting majority: `Drain` and `FinishDrain` are refused, when they are applied,
//! if the voters that can still be counted on would not be a majority of every voter set in
//! force. A down voter is replaced only once a spare is ready, and the replacement needs a
//! majority of the old set too, so a mainframe that let its voters fall below one could never
//! commit again.

use super::assert_rejected_for;
use super::drain::{drain, finish};
use super::moves::applied;
use crate::membership::tests::{mainframe, mark_down, set};
use crate::state::MachineStatus;

const REFUSED_DRAIN: &str = "the voters would be left without a majority: add a machine, or \
                             wait until the voter retired before has been replaced";
const REFUSED_FINISH: &str = "the voters would be left without a majority: wait until the voter \
                              that is down has been replaced";

#[test]
fn with_three_voters_and_no_spare_a_second_voter_is_not_retired() {
    let mut state = mainframe(&[1, 2, 3], &[], &[]);
    applied(&mut state, &drain(2));

    // While the first drains, and once it is down and nobody took its place.
    assert_rejected_for(&mut state, &drain(3), REFUSED_DRAIN);
    applied(&mut state, &finish(2));
    assert_eq!(
        state.machine(2).map(|record| record.status),
        Some(MachineStatus::Down)
    );
    for node in [1, 3] {
        assert_rejected_for(&mut state, &drain(node), REFUSED_DRAIN);
    }
}

#[test]
fn with_a_spare_a_second_voter_is_retired_once_the_first_is_replaced() {
    let mut state = mainframe(&[1, 2, 3], &[4], &[]);
    applied(&mut state, &drain(2));
    applied(&mut state, &finish(2));
    assert_rejected_for(&mut state, &drain(3), REFUSED_DRAIN);

    // Half way through the replacement the old voters' majority is still needed.
    state.set_membership(vec![set(&[1, 2, 3]), set(&[1, 3, 4])], set(&[]));
    assert_rejected_for(&mut state, &drain(3), REFUSED_DRAIN);

    state.set_membership(vec![set(&[1, 3, 4])], set(&[]));
    applied(&mut state, &drain(3));
}

#[test]
fn a_founder_that_is_the_only_voter_is_not_retired_and_the_other_machine_is() {
    let mut state = mainframe(&[1], &[2], &[]);

    assert_rejected_for(&mut state, &drain(1), REFUSED_DRAIN);
    applied(&mut state, &drain(2));
    applied(&mut state, &finish(2));
}

#[test]
fn a_drain_finishes_only_once_a_voter_that_went_down_is_replaced() {
    let mut state = mainframe(&[1, 2, 3], &[4], &[]);
    applied(&mut state, &drain(2));
    mark_down(&mut state, 3);

    assert_rejected_for(&mut state, &finish(2), REFUSED_FINISH);
    state.set_membership(vec![set(&[1, 2, 3]), set(&[1, 2, 4])], set(&[]));
    assert_rejected_for(&mut state, &finish(2), REFUSED_FINISH);

    state.set_membership(vec![set(&[1, 2, 4])], set(&[]));
    applied(&mut state, &finish(2));
}

#[test]
fn a_voter_is_not_retired_while_another_is_down() {
    let mut state = mainframe(&[1, 2, 3], &[], &[]);
    mark_down(&mut state, 3);

    assert_rejected_for(&mut state, &drain(2), REFUSED_DRAIN);
}

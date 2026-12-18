//! What a consistent state is: the facts [`State::apply`] keeps true and relies on. A state made
//! by applying commands always is one, so only a state that was read, as a snapshot is, needs the
//! check.

use std::collections::BTreeSet;

use super::{MOVES_AT_ONCE, MachineStatus, NodeId, State};

impl State {
    /// Checks that the numbers and names of the state agree with each other.
    ///
    /// # Errors
    ///
    /// Names the first field of the state's message that contradicts the rest.
    pub(crate) fn check_consistency(&self) -> Result<(), &'static str> {
        self.check_drains()?;
        self.check_placements()?;
        self.check_restarts()?;
        self.check_moves()?;
        self.check_last_moves()
    }

    /// A draining machine has the record of its drain, and a machine that is not draining and
    /// never was has none; one that went down may have it. The drain's first move id was the
    /// next one when it began, and the counter only grows, so it is at most the next one now.
    fn check_drains(&self) -> Result<(), &'static str> {
        for record in self.machines.values() {
            let as_status_says = match record.status {
                MachineStatus::Joining | MachineStatus::Up => record.drain.is_none(),
                MachineStatus::Draining => record.drain.is_some(),
                MachineStatus::Down => true,
            };
            require(as_status_says, "MachineRecord.drain")?;
            if let Some(drain) = &record.drain {
                require(
                    (1..=self.next_move_id()).contains(&drain.first_move_id),
                    "DrainRecord.first_move_id",
                )?;
            }
        }

        Ok(())
    }

    /// Each placement is of a deployed app, on a machine that is not down, under an incarnation
    /// of its own that the counter has passed.
    fn check_placements(&self) -> Result<(), &'static str> {
        let mut incarnations = BTreeSet::new();
        for (app, placement) in &self.placements {
            require(self.apps.contains_key(app), "PlacementEntry.app")?;
            require(self.may_hold_a_unit(placement.node), "PlacementEntry.node")?;
            require(
                (1..=self.last_incarnation).contains(&placement.incarnation)
                    && incarnations.insert(placement.incarnation),
                "PlacementEntry.incarnation",
            )?;
            require(
                placement.carried.is_none_or(|id| self.was_begun(id)),
                "PlacementEntry.carried",
            )?;
        }

        Ok(())
    }

    /// Each restart is of the unit a deployed app has now.
    fn check_restarts(&self) -> Result<(), &'static str> {
        for (app, restart) in &self.restarts {
            require(self.apps.contains_key(app), "RestartEntry.app")?;
            require(
                self.placements
                    .get(app)
                    .is_some_and(|placement| placement.incarnation == restart.incarnation),
                "UnitRestart.incarnation",
            )?;
        }

        Ok(())
    }

    /// No more moves run than may, and each is of a placed unit towards a machine that is `Up`
    /// and not the one the unit is on. A move of an app with no placement, or towards a machine
    /// already down, would never be ended by marking a machine down; one towards a draining
    /// machine was ended when the drain began. One move runs at a time and a begin sets the
    /// counter, so a move in progress has the last id given out.
    fn check_moves(&self) -> Result<(), &'static str> {
        require(self.moves.len() <= MOVES_AT_ONCE, "State.moves")?;
        for (app, moving) in &self.moves {
            let placement = self.placements.get(app).ok_or("MoveEntry.app")?;
            require(
                self.was_begun(moving.id) && moving.id == self.last_move_id,
                "MoveEntry.id",
            )?;
            let target_up = self
                .machines
                .get(&moving.to)
                .is_some_and(|record| record.status == MachineStatus::Up);
            require(target_up && moving.to != placement.node, "MoveEntry.to")?;
        }

        Ok(())
    }

    /// Each last move is of a deployed app, between registered machines.
    fn check_last_moves(&self) -> Result<(), &'static str> {
        for (app, last) in &self.last_moves {
            require(self.apps.contains_key(app), "LastMoveEntry.app")?;
            require(self.was_begun(last.id), "LastMoveEntry.id")?;
            require(self.machines.contains_key(&last.from), "LastMoveEntry.from")?;
            require(self.machines.contains_key(&last.to), "LastMoveEntry.to")?;
        }

        Ok(())
    }

    /// Whether `node` is registered and not down: marking a machine down clears it of units for
    /// good.
    fn may_hold_a_unit(&self, node: NodeId) -> bool {
        self.machines
            .get(&node)
            .is_some_and(|record| record.status != MachineStatus::Down)
    }

    /// Whether `id` is the id of a move that was begun.
    fn was_begun(&self, id: u64) -> bool {
        (1..=self.last_move_id).contains(&id)
    }
}

fn require(holds: bool, field: &'static str) -> Result<(), &'static str> {
    holds.then_some(()).ok_or(field)
}

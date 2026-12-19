//! Every command there is, through the wire and back. A group's decoder refuses a kind it does
//! not list, which the compiler cannot see, so each command has to be sent to show it reads back.

use big_iron_identity::Authority;
use big_iron_proto::generated::bigiron::v1 as proto;

use super::{Draws, FOUNDER, NOW, app, command_bytes, found, info, round_trip};
use crate::app::Component;
use crate::state::{AppCommand, Command, MachineCommand, MoveCommand, MoveFailure, RestartReason};

/// Takes one `pattern => sample` line for each command and returns the samples. The same patterns
/// make a `match` over `Command` with no `_` arm, so a new command does not compile until it has a
/// line, and with it a sample.
macro_rules! one_of_each_command {
    ($($pattern:pat => $sample:expr,)+) => {{
        let line_of = |command: &Command| match command {
            $($pattern => stringify!($pattern),)+
        };
        [$((stringify!($pattern), $sample)),+].map(|(line, sample)| {
            assert_eq!(line_of(&sample), line, "the sample is of another command");
            sample
        })
    }};
}

#[test]
fn every_command_round_trips() {
    let authority = Authority::create().expect("authority");
    let commands = one_of_each_command! {
        Command::Found { .. } => found(&authority),
        Command::Machine(MachineCommand::Commission { .. }) =>
            Command::Machine(MachineCommand::Commission {
                code: Draws(1).key().code(),
                issued_at: NOW,
                expires_at: NOW + 1,
            }),
        Command::Machine(MachineCommand::Admit { .. }) =>
            Command::Machine(MachineCommand::Admit {
                key: Draws(2).key(),
                node: 2,
                info: info("alpha", "192.0.2.2:7443"),
                now: NOW,
            }),
        Command::Machine(MachineCommand::MarkDown { .. }) =>
            Command::Machine(MachineCommand::MarkDown { node: 2 }),
        Command::Machine(MachineCommand::Drain { .. }) =>
            Command::Machine(MachineCommand::Drain { node: 3 }),
        Command::Machine(MachineCommand::FinishDrain { .. }) =>
            Command::Machine(MachineCommand::FinishDrain { node: 4 }),
        Command::App(AppCommand::Deploy { .. }) =>
            Command::App(AppCommand::Deploy {
                name: app("web"),
                port: 8080,
                component: Component::new(vec![1]),
            }),
        Command::App(AppCommand::Place { .. }) =>
            Command::App(AppCommand::Place { app: app("web"), node: FOUNDER }),
        Command::App(AppCommand::NoteRestart { .. }) =>
            Command::App(AppCommand::NoteRestart {
                app: app("web"),
                incarnation: 1,
                reason: RestartReason::Stuck,
                at: NOW,
            }),
        Command::Move(MoveCommand::Begin { .. }) =>
            Command::Move(MoveCommand::Begin { id: 1, app: app("web"), to: 2, now: NOW }),
        Command::Move(MoveCommand::Complete { .. }) =>
            Command::Move(MoveCommand::Complete {
                app: app("web"),
                id: 1,
                frozen_millis: 40,
                now: NOW,
            }),
        Command::Move(MoveCommand::Abort { .. }) =>
            Command::Move(MoveCommand::Abort {
                app: app("web"),
                id: 1,
                reason: MoveFailure::Busy,
                now: NOW,
            }),
    };

    for command in commands {
        let read = round_trip::<_, proto::Command>(command.clone());
        // By value, so that a field the encoder left out shows. `Found` carries the authority,
        // which cannot be compared, so its bytes are.
        let same = match (&read, &command) {
            (Command::Machine(read), Command::Machine(sent)) => read == sent,
            (Command::App(read), Command::App(sent)) => read == sent,
            (Command::Move(read), Command::Move(sent)) => read == sent,
            _ => command_bytes(&read) == command_bytes(&command),
        };
        assert!(same, "{command}");
    }
}

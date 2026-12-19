//! The `bi` command-line tool, the operator's tool. It is also a library so tests can drive a
//! mainframe the way a person would.

use std::error::Error;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

mod app_move;
mod decommission;

use bi::Operator;
use big_iron_identity::{JoinAddress, JoinCode, is_operator_name};
use big_iron_mainframe::api::MainframeStatus;
use big_iron_mainframe::{
    AppFate, AppStatusLine, DrainRecord, MachineStatus, MoveEnd, MoveFailure, NodeId,
    RestartReason, UnitRestart,
};
use clap::{Parser, Subcommand};

/// Manage a big-iron mainframe from this computer.
#[derive(Parser)]
#[command(name = "bi", version)]
struct Cli {
    /// The operator file [default: $BI_CONFIG, else ~/.config/big-iron/operator.toml]
    #[arg(long, global = true, value_name = "path")]
    config: Option<PathBuf>,
    /// Reach the mainframe at these addresses for this run instead of the stored ones; with
    /// `connect`, instead of the ones in the join address, and they are stored.
    #[arg(long = "endpoint", global = true, value_name = "ip:port")]
    endpoints: Vec<SocketAddr>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Make the operator key and print the bi.operator= setting for the first machine.
    Init {
        /// The operator name [default: the current user name, else `operator`]
        #[arg(long)]
        name: Option<String>,
    },
    /// Collect the operator's certificate from the mainframe at a join address.
    Connect {
        /// `<authority fingerprint>@<ip:port>[,<ip:port>...]`
        #[arg(value_name = "join address")]
        address: String,
    },
    /// The mainframe as a whole.
    #[command(subcommand)]
    Mainframe(MainframeCommand),
    /// One machine.
    #[command(subcommand)]
    Machine(MachineCommand),
    /// One app.
    #[command(subcommand)]
    App(AppCommand),
    /// Deploy a WebAssembly component as an app, or replace the component of an app.
    Deploy {
        /// The app's name: lowercase letters, digits and `-`, starting with a letter.
        name: String,
        /// The component file.
        #[arg(value_name = "file.wasm")]
        file: PathBuf,
        /// The TCP port the app answers on, on every machine.
        #[arg(long)]
        port: u16,
    },
}

#[derive(Subcommand)]
enum MainframeCommand {
    /// Show every machine and who votes.
    Status {
        /// Print the status as JSON on one line.
        #[arg(long)]
        json: bool,
    },
    /// Print the join address a new machine is given as bi.join=.
    Address,
}

#[derive(Subcommand)]
enum AppCommand {
    /// Move an app's unit, with its state, to another machine, and say how that move ended.
    Move {
        /// The app's name.
        app: String,
        /// The machine to move it to.
        machine: String,
    },
}

#[derive(Subcommand)]
enum MachineCommand {
    /// Let in the machine that shows this join code on its console, for 15 minutes.
    Commission {
        #[arg(value_name = "join code")]
        code: String,
    },
    /// Retire a machine for good: its apps move to other machines with their state, it finishes the
    /// requests passing through it, and then it is marked down and stops itself. Says, for each
    /// app, whether it moved or started fresh elsewhere and why. Refused when the voters would be
    /// left without a majority: add a machine first, or wait until a voter retired before has been
    /// replaced. To bring the machine back, start it again and commission its new join code.
    ///
    /// Follows the machine the mainframe retires until it is down. Give more than one --endpoint:
    /// the machine bi talks to may be the one that stops, and then bi asks the next. When no
    /// machine answers any more, bi says so and what it last saw, not that the drain goes on.
    Decommission {
        /// The machine's name.
        name: String,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("cannot start the async runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

/// Runs one command. Only what a script reads goes to standard output.
async fn run(cli: Cli) -> Result<(), Box<dyn Error>> {
    let path = match cli.config {
        Some(path) => path,
        None => default_config()?,
    };

    match cli.command {
        Command::Init { name } => {
            let name = name.unwrap_or_else(|| {
                std::env::var("USER")
                    .ok()
                    .filter(|user| is_operator_name(user))
                    .unwrap_or_else(|| "operator".to_owned())
            });
            let grant = Operator::init(&path, &name)?;
            let setting = format!("{}:{}", grant.name, grant.key);
            println!("bi.operator={setting}");
            eprintln!("the operator key is in {}", path.display());
            eprintln!(
                "put bi.operator={setting} on the first machine's kernel command line, or pass --operator {setting} when running big-iron directly"
            );
        }

        Command::Connect { address } => {
            let address: JoinAddress = address.parse()?;
            let operator = Operator::connect(&path, &address, cli.endpoints).await?;
            println!("connected to mainframe as {}", operator.name());
        }

        Command::Mainframe(command) => run_mainframe(command, &path, cli.endpoints).await?,
        Command::Machine(command) => run_machine(command, &path, cli.endpoints).await?,
        Command::App(AppCommand::Move { app, machine }) => {
            app_move::move_app(&load(&path, cli.endpoints)?, &app, &machine).await?;
        }

        Command::Deploy { name, file, port } => {
            let component = std::fs::read(&file)
                .map_err(|error| format!("cannot read {}: {error}", file.display()))?;
            load(&path, cli.endpoints)?
                .deploy(&name, port, component)
                .await?;
            println!("deployed {name} on port {port}");
        }
    }

    Ok(())
}

/// Runs one `bi mainframe` subcommand.
async fn run_mainframe(
    command: MainframeCommand,
    path: &std::path::Path,
    endpoints: Vec<SocketAddr>,
) -> Result<(), Box<dyn Error>> {
    match command {
        MainframeCommand::Status { json } => {
            let (endpoint, status) = load(path, endpoints)?.status_from().await?;
            if !status.connected {
                eprintln!(
                    "warning: {endpoint} is disconnected from the mainframe; this may be out of date"
                );
            }

            if json {
                println!("{}", serde_json::to_string(&status)?);
            } else {
                print!("{}", status_table(&status));
            }
        }

        MainframeCommand::Address => {
            println!("{}", load(path, endpoints)?.join_address().await?);
        }
    }

    Ok(())
}

/// Runs one `bi machine` subcommand.
async fn run_machine(
    command: MachineCommand,
    path: &std::path::Path,
    endpoints: Vec<SocketAddr>,
) -> Result<(), Box<dyn Error>> {
    match command {
        MachineCommand::Commission { code } => {
            // Refused here, before anything is sent, when it is not a join code.
            let code: JoinCode = code.parse()?;
            let commissioned = load(path, endpoints)?.commission(&code).await?;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_secs());
            let minutes = (commissioned.expires_at.saturating_sub(now) + 30) / 60;
            println!(
                "commissioned {}, valid for {minutes} minutes",
                commissioned.code
            );
        }

        MachineCommand::Decommission { name } => {
            decommission::decommission(&load(path, endpoints)?, &name).await?;
        }
    }

    Ok(())
}

/// `$BI_CONFIG`, else `~/.config/big-iron/operator.toml`.
fn default_config() -> Result<PathBuf, Box<dyn Error>> {
    if let Some(path) = std::env::var_os("BI_CONFIG").filter(|path| !path.is_empty()) {
        return Ok(PathBuf::from(path));
    }

    let home = std::env::home_dir().ok_or("there is no home directory: pass --config <path>")?;
    Ok(home.join(".config").join("big-iron").join("operator.toml"))
}

/// The stored operator, reaching the mainframe at `endpoints` instead when any are given.
fn load(path: &std::path::Path, endpoints: Vec<SocketAddr>) -> Result<Operator, bi::OperatorError> {
    let operator = Operator::load(path)?;
    Ok(if endpoints.is_empty() {
        operator
    } else {
        operator.with_endpoints(endpoints)
    })
}

/// The status as two tables, machines and apps, columns aligned, with a summary line above and
/// the storage used by apps below.
fn status_table(status: &MainframeStatus) -> String {
    let machines = &status.status.machines;
    let plural = |count: usize, word: &str| {
        if count == 1 {
            format!("{count} {word}")
        } else {
            format!("{count} {word}s")
        }
    };
    let leader = status
        .leader
        .as_ref()
        .map_or_else(|| "no leader".to_owned(), |name| format!("leader {name}"));
    // The machines by status: always how many are up, then the others when there are any.
    let count =
        |wanted: MachineStatus| machines.iter().filter(|line| line.status == wanted).count();
    let mut parts = vec![format!(
        "{} up",
        plural(count(MachineStatus::Up), "machine")
    )];
    for (wanted, word) in [
        (MachineStatus::Joining, "joining"),
        (MachineStatus::Draining, "draining"),
        (MachineStatus::Down, "down"),
    ] {
        let others = count(wanted);
        if others > 0 {
            parts.push(format!("{others} {word}"));
        }
    }

    parts.push(plural(status.status.voters.len(), "voter"));
    // Until it is over, the replaced voters' majority is needed as well.
    if status.status.replaced_voters.is_some() {
        parts.push("a change of voters under way".to_owned());
    }

    parts.push(leader);
    let summary = parts.join(", ");

    let machine_name = |node: NodeId| {
        machines
            .iter()
            .find(|line| line.node == node)
            .map_or_else(|| format!("{node:016x}"), |line| line.name.clone())
    };
    let mut rows = vec![[
        "MACHINE".to_owned(),
        "NODE".to_owned(),
        "ARCH".to_owned(),
        "ADDRESS".to_owned(),
        "STATUS".to_owned(),
        "VOTES".to_owned(),
        "DRAIN".to_owned(),
    ]];
    rows.extend(machines.iter().map(|line| {
        let state = match line.status {
            MachineStatus::Joining => "joining",
            MachineStatus::Up => "up",
            MachineStatus::Draining => "draining",
            MachineStatus::Down => "down",
        };
        [
            line.name.clone(),
            format!("{:016x}", line.node),
            line.arch.clone(),
            line.address.to_string(),
            state.to_owned(),
            if line.voter { "yes" } else { "no" }.to_owned(),
            line.drain
                .as_ref()
                .map(|drain| drain_text(drain, machine_name))
                .unwrap_or_default(),
        ]
    }));

    let mut apps = vec![[
        "APP".to_owned(),
        "PORT".to_owned(),
        "PLACED ON".to_owned(),
        "MOVE".to_owned(),
        "LAST RESTART".to_owned(),
    ]];
    apps.extend(status.status.apps.iter().map(|line| {
        [
            line.name.to_string(),
            line.port.to_string(),
            line.placed_on.clone().unwrap_or_else(|| "-".to_owned()),
            move_text(line),
            line.last_restart
                .as_ref()
                .map(restart_text)
                .unwrap_or_default(),
        ]
    }));

    // The summary's label shares the first column of the machines.
    let (machines, first) = aligned(&rows, "MAINFRAME".len());
    let (apps, _) = aligned(&apps, 0);
    let storage = &status.status.storage;
    format!(
        "{:<first$}  {summary}\n{machines}\n{apps}\nSTORAGE  {} of {} used by apps\n",
        "MAINFRAME",
        mebibytes(storage.used),
        mebibytes(storage.budget),
    )
}

/// What an app's line says of its moves: the move in progress, such as `moving to third`, else the
/// last move, such as `moved to third (frozen 1.4 s)` or `move to third given up: busy`, else
/// nothing.
fn move_text(line: &AppStatusLine) -> String {
    if let Some(moving) = &line.moving {
        return format!("moving to {}", moving.to);
    }

    let Some(last) = &line.last_move else {
        return String::new();
    };
    match last.end {
        MoveEnd::Completed { frozen_millis } => {
            format!(
                "moved to {} (frozen {})",
                last.to,
                app_move::frozen_time(frozen_millis)
            )
        }

        MoveEnd::Aborted(failure) => {
            format!("move to {} given up: {}", last.to, failure_text(failure))
        }
    }
}

/// What a machine held when its drain began and what became of each app, such as
/// `api moved to second, web staying (busy)`, or `held nothing`. `name_of` names a machine.
fn drain_text(drain: &DrainRecord, name_of: impl Fn(NodeId) -> String) -> String {
    if drain.apps.is_empty() {
        return "held nothing".to_owned();
    }

    let apps: Vec<String> = drain
        .apps
        .iter()
        .map(|(app, fate)| {
            let (became, given_up) = match *fate {
                AppFate::Staying { given_up } => ("staying".to_owned(), given_up),
                AppFate::Moved { to } => (format!("moved to {}", name_of(to)), None),
                AppFate::Left { given_up } => ("left behind".to_owned(), given_up),
            };
            match given_up {
                Some(failure) => format!("{app} {became} ({})", failure_text(failure)),
                None => format!("{app} {became}"),
            }
        })
        .collect();
    apps.join(", ")
}

/// Why a move was given up, in plain words.
fn failure_text(failure: MoveFailure) -> &'static str {
    match failure {
        MoveFailure::Busy => "busy",
        MoveFailure::HoldsHandles => "holds handles",
        MoveFailure::Full => "full",
        MoveFailure::NotMovable => "not movable",
        MoveFailure::TargetFailed => "target failed",
        MoveFailure::TimedOut => "timed out",
        MoveFailure::Superseded => "superseded",
    }
}

/// When a unit restarted, as a time of day in UTC, and why in plain words, such as
/// `restarted 14:02:11 UTC: the unit crashed`.
fn restart_text(restart: &UnitRestart) -> String {
    let why = match restart.reason {
        RestartReason::Trapped => "the unit crashed",
        RestartReason::OutOfMemory => "the unit ran out of memory",
        RestartReason::Stuck => "a request ran well past its deadline",
    };
    let time = restart.at % (24 * 60 * 60);
    format!(
        "restarted {:02}:{:02}:{:02} UTC: {why}",
        time / 3600,
        time % 3600 / 60,
        time % 60
    )
}

/// `rows` as lines with each column as wide as its widest cell and the first at least `first`
/// wide, and the first column's width.
fn aligned<const N: usize>(rows: &[[String; N]], first: usize) -> (String, usize) {
    let mut widths = [0; N];
    if let Some(width) = widths.first_mut() {
        *width = first;
    }

    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.len());
        }
    }

    let mut table = String::new();
    for row in rows {
        let cells: Vec<String> = row
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect();
        table.push_str(cells.join("  ").trim_end());
        table.push('\n');
    }

    (table, widths.first().copied().unwrap_or(first))
}

/// Bytes in MiB for a person: a whole number as it is, else rounded to one decimal.
fn mebibytes(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    if bytes.is_multiple_of(MIB) {
        format!("{} MiB", bytes / MIB)
    } else {
        let tenths = (bytes.saturating_mul(10) + MIB / 2) / MIB;
        format!("{}.{} MiB", tenths / 10, tenths % 10)
    }
}

#[cfg(test)]
mod tests {
    use big_iron_mainframe::{AppFate, AppName, DrainRecord, MoveFailure, NodeId};

    use super::drain_text;

    fn drain(apps: &[(&str, AppFate)]) -> DrainRecord {
        DrainRecord {
            apps: apps
                .iter()
                .map(|(app, fate)| (app.parse::<AppName>().expect("app name"), *fate))
                .collect(),
        }
    }

    fn name_of(node: NodeId) -> String {
        format!("machine-{node}")
    }

    #[test]
    fn a_drain_is_said_as_the_apps_it_held_and_what_became_of_each() {
        let record = drain(&[
            ("web", AppFate::Moved { to: 2 }),
            (
                "api",
                AppFate::Staying {
                    given_up: Some(MoveFailure::Busy),
                },
            ),
            ("db", AppFate::Left { given_up: None }),
        ]);
        assert_eq!(
            drain_text(&record, name_of),
            "api staying (busy), db left behind, web moved to machine-2"
        );
        assert_eq!(drain_text(&drain(&[]), name_of), "held nothing");
    }
}

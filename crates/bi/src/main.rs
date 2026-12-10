//! The `bi` command-line tool, the operator's tool. It is also a library so tests can drive a
//! mainframe the way a person would.

use std::error::Error;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use bi::Operator;
use big_iron_identity::{JoinAddress, JoinCode, is_operator_name};
use big_iron_mainframe::MachineStatus;
use big_iron_mainframe::api::MainframeStatus;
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
enum MachineCommand {
    /// Let in the machine that shows this join code on its console, for 15 minutes.
    Commission {
        #[arg(value_name = "join code")]
        code: String,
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

        Command::Mainframe(MainframeCommand::Status { json }) => {
            let status = load(&path, cli.endpoints)?.status().await?;
            if json {
                println!("{}", serde_json::to_string(&status)?);
            } else {
                print!("{}", status_table(&status));
            }
        }

        Command::Mainframe(MainframeCommand::Address) => {
            println!("{}", load(&path, cli.endpoints)?.join_address().await?);
        }

        Command::Machine(MachineCommand::Commission { code }) => {
            // Refused here, before anything is sent, when it is not a join code.
            let code: JoinCode = code.parse()?;
            let commissioned = load(&path, cli.endpoints)?.commission(&code).await?;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_secs());
            let minutes = (commissioned.expires_at.saturating_sub(now) + 30) / 60;
            println!(
                "commissioned {}, valid for {minutes} minutes",
                commissioned.code
            );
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

/// The status as a table with a summary line, columns aligned.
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
    let summary = format!(
        "{}, {}, {leader}",
        plural(machines.len(), "machine"),
        plural(status.status.voters.len(), "voter"),
    );

    let mut rows = vec![[
        "MACHINE".to_owned(),
        "NODE".to_owned(),
        "ARCH".to_owned(),
        "ADDRESS".to_owned(),
        "STATUS".to_owned(),
        "VOTES".to_owned(),
    ]];
    rows.extend(machines.iter().map(|line| {
        let state = match line.status {
            MachineStatus::Joining => "joining",
            MachineStatus::Up => "up",
            MachineStatus::Down => "down",
        };
        [
            line.name.clone(),
            format!("{:016x}", line.node),
            line.arch.clone(),
            line.address.to_string(),
            state.to_owned(),
            if line.voter { "yes" } else { "no" }.to_owned(),
        ]
    }));

    // The summary's label shares the first column.
    let mut widths = [0; 6];
    widths[0] = "MAINFRAME".len();
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.len());
        }
    }

    let mut table = format!("{:<width$}  {summary}\n", "MAINFRAME", width = widths[0]);
    for row in &rows {
        let cells: Vec<String> = row
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect();
        table.push_str(cells.join("  ").trim_end());
        table.push('\n');
    }

    table
}

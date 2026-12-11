//! The `big-iron` program. Its top-level function reads as the life of a machine: get an
//! identity, start listening, take part in the mainframe, and keep local state in line with the
//! replicated state.

use std::future::Future;
use std::pin::pin;
use std::time::Duration;

use big_iron::config::MachineConfig;
use big_iron::machine::{Machine, MachineError};

/// How often a joining machine shows its join code again while it waits.
const WAITING_REMINDER: Duration = Duration::from_secs(60);

fn main() {
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(std::io::stdout)
        .init();

    #[cfg(target_os = "linux")]
    if std::process::id() == 1 {
        run_as_first_process();
    }

    let config = match MachineConfig::from_program_arguments(std::env::args_os()) {
        Ok(config) => config,
        Err(error) => error.exit(),
    };
    let status = match tokio::runtime::Runtime::new() {
        Ok(runtime) => match runtime.block_on(run(config, interrupted())) {
            Ok(()) => 0,
            Err(MachineError::NothingToDo) => 2,
            Err(_) => 1,
        },
        Err(error) => {
            println!("big-iron: start the async runtime: {error}");
            1
        }
    };
    std::process::exit(status);
}

/// Boots the machine as the kernel's first process. Never returns: if the first process exits,
/// the kernel panics.
#[cfg(target_os = "linux")]
fn run_as_first_process() -> ! {
    use big_iron::boot;

    match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime.block_on(async {
            match boot::prepare().await {
                Ok(config) => {
                    let shutdown = async {
                        let reason = boot::supervise_until_shutdown().await;
                        tracing::info!(%reason, "shutting down");
                    };
                    // With nothing to do, keep running so the line stays on the console.
                    if let Err(MachineError::NothingToDo) = run(config, shutdown).await {
                        let reason = boot::supervise_until_shutdown().await;
                        tracing::info!(%reason, "shutting down");
                    }
                }

                Err(error) => println!("big-iron: boot failed: {error}"),
            }
        }),
        Err(error) => println!("big-iron: boot failed: start the async runtime: {error}"),
    }

    let error = boot::power_off();
    tracing::error!(%error, "could not power off; waiting forever");
    loop {
        std::thread::park();
    }
}

/// Resolves on Ctrl-C. If Ctrl-C cannot be watched it never resolves, and the machine runs until
/// it is killed.
async fn interrupted() {
    if let Err(error) = tokio::signal::ctrl_c().await {
        tracing::error!(%error, "cannot watch for Ctrl-C");
        std::future::pending::<()>().await;
    }
}

/// The life of a machine, the same whichever way it was started: prepare, show the join code if
/// it has one, start, and run until it can no longer run or `shutdown` resolves. `shutdown` is
/// watched while it starts too, so a machine nobody commissions can still be shut down. The
/// lines it prints are what people and the test rig read; they use `println!` so their format
/// does not depend on the logger.
async fn run(
    config: MachineConfig,
    shutdown: impl Future<Output = ()>,
) -> Result<(), MachineError> {
    let mut shutdown = pin!(shutdown);
    let name = config.name.clone();
    let prepared = match Machine::prepare(config).await {
        Ok(prepared) => prepared,
        Err(MachineError::NothingToDo) => {
            println!(
                "big-iron: nothing to do: pass --found with --operator to start a new mainframe, or --join <join address> to join one"
            );
            return Err(MachineError::NothingToDo);
        }

        Err(error) => {
            println!("big-iron: cannot start: {error}");
            return Err(error);
        }
    };

    // Only a joiner has a code, so only a founder goes without one.
    let code = prepared.join_code();
    if let Some(code) = code {
        println!("big-iron: waiting to be commissioned name={name} code={code}");
    }

    let mut starting = pin!(prepared.start());
    let mut reminders = tokio::time::interval_at(
        tokio::time::Instant::now() + WAITING_REMINDER,
        WAITING_REMINDER,
    );
    let mut machine = loop {
        tokio::select! {
            started = &mut starting => match started {
                Ok(machine) => break machine,
                Err(error) => {
                    println!("big-iron: cannot start: {error}");
                    return Err(error);
                }
            },
            _ = reminders.tick() => {
                if let Some(code) = code {
                    println!("big-iron: waiting to be commissioned name={name} code={code}");
                }
            }
            () = &mut shutdown => {
                println!("big-iron: shut down before starting");
                return Ok(());
            }
        }
    };

    println!(
        "big-iron: ready name={name} node={} address={}",
        machine.node(),
        machine.address()
    );
    if code.is_none() {
        println!(
            "big-iron: founded a new mainframe join={}",
            machine.join_address()
        );
    }

    let result = tokio::select! {
        stopped = machine.stopped() => stopped,
        () = &mut shutdown => Ok(()),
    };
    if let Err(MachineError::MarkedDown) = result {
        println!(
            "big-iron: marked down by the mainframe; start again and have an operator commission the new join code to rejoin"
        );
    }

    machine.stop().await;
    if let Err(error) = &result {
        println!("big-iron: stopped: {error}");
    }

    result
}

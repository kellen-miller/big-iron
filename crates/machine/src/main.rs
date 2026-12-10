//! The `big-iron` program. Its top-level function reads as the life of a machine: get an
//! identity, start listening, take part in the mainframe, and keep local state in line with the
//! replicated state.

use big_iron::config::MachineConfig;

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
    print_ready_line(&config);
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
                    print_ready_line(&config);
                    let reason = boot::supervise_until_shutdown().await;
                    tracing::info!(%reason, "shutting down");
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

/// Prints the line the test rig waits for. Printed with `println!` so its format does not
/// depend on the logger.
fn print_ready_line(config: &MachineConfig) {
    println!(
        "big-iron: ready name={} address={}",
        config.name,
        config.reachable_address()
    );
}

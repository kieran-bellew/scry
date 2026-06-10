//! Binary entrypoint. Delegates to [`scry::run`], printing any error to stderr
//! and exiting non-zero on failure.
//!
//! Hidden packaging subcommands (`generate-completions`, `generate-man`) are
//! handled first and exit before the interactive TUI starts.
//!
//! Before anything else we install the crash-reporting panic hook and enable
//! opt-in file logging (`SCRY_LOG`), so a panic during startup or the TUI is
//! captured to a crash file and the terminal is left in a sane state.

fn main() {
    // Install the crash-report panic hook first, so the TUI's terminal-restore
    // hook (installed later in `terminal.rs`) wraps it and runs it after the
    // terminal is restored. Enable file logging if `SCRY_LOG` is set.
    scry::install_panic_hook();
    scry::init_logging();

    match scry::handle_generate_command() {
        Ok(true) => return,
        Ok(false) => {}
        Err(error) => {
            eprintln!("scry failed: {error:#}");
            std::process::exit(1);
        }
    }

    if let Err(error) = scry::run() {
        eprintln!("scry failed: {error:#}");
        std::process::exit(1);
    }
}

//! Binary entrypoint. Delegates to [`scry::run`], printing any error to stderr
//! and exiting non-zero on failure.
//!
//! Hidden packaging subcommands (`generate-completions`, `generate-man`) are
//! handled first and exit before the interactive TUI starts.

fn main() {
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

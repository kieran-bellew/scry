//! Binary entrypoint. Delegates to [`scry::run`], printing any error to stderr
//! and exiting non-zero on failure.

fn main() {
    if let Err(error) = scry::run() {
        eprintln!("scry failed: {error:#}");
        std::process::exit(1);
    }
}

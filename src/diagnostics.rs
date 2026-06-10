//! Crash reporting and opt-in file logging.
//!
//! Two diagnostic facilities, both writing under the per-user XDG state dir
//! (`$XDG_STATE_HOME/scry/` or `~/.local/state/scry/`):
//!
//! * [`install_panic_hook`] installs a `std::panic` hook *before* the TUI
//!   starts. On a panic it force-captures a backtrace and writes a crash
//!   report (including the build version from `SCRY_GIT_DESCRIBE`) to a
//!   timestamped crash file. The TUI later wraps this hook with its own
//!   terminal-restore hook (see `terminal.rs`), so by the time this runs raw
//!   mode / the alternate screen have already been torn down.
//! * [`init_logging`] enables a minimal file logger when `SCRY_LOG` is set.
//!   Log records go to a file in the state dir and **never** to stderr (stderr
//!   would corrupt the TUI). When `SCRY_LOG` is unset, logging is a no-op.

use std::backtrace::Backtrace;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::panic::PanicHookInfo;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

/// Build revision embedded at compile time by `build.rs`. Empty when built
/// outside a git checkout.
const GIT_DESCRIBE: &str = env!("SCRY_GIT_DESCRIBE");

/// Resolve the per-user state directory for scry, creating it if necessary.
///
/// Honors `$XDG_STATE_HOME` when set to an absolute path, otherwise falls back
/// to `$HOME/.local/state`. Returns `None` if no usable base directory can be
/// determined (e.g. neither variable is set), so callers degrade gracefully
/// rather than panicking inside the panic hook.
pub fn state_dir() -> Option<PathBuf> {
    let base = state_dir_base()?;
    let dir = base.join("scry");
    // Best-effort: if the directory cannot be created we still return the path
    // so the caller can surface its own write error.
    let _ = fs::create_dir_all(&dir);
    Some(dir)
}

/// Compute the state-dir base from the environment without touching the
/// filesystem. Split out from [`state_dir`] so it is unit-testable.
fn state_dir_base_from(xdg_state_home: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
    if let Some(xdg) = xdg_state_home {
        let path = PathBuf::from(xdg);
        if path.is_absolute() {
            return Some(path);
        }
    }
    let home = home?;
    if home.is_empty() {
        return None;
    }
    Some(PathBuf::from(home).join(".local").join("state"))
}

fn state_dir_base() -> Option<PathBuf> {
    state_dir_base_from(
        std::env::var("XDG_STATE_HOME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
    )
}

/// Build the crash-file path for a given state dir and timestamp.
///
/// The filename is `crash-<unix-seconds>-<pid>.log` so concurrent or repeated
/// crashes do not clobber one another. Pure and deterministic for testing.
pub fn crash_file_path(state_dir: &std::path::Path, unix_seconds: u64, pid: u32) -> PathBuf {
    state_dir.join(format!("crash-{unix_seconds}-{pid}.log"))
}

/// Render the human-readable crash report body. Pure for testing.
fn render_crash_report(info: &PanicHookInfo<'_>, backtrace: &Backtrace) -> String {
    // PanicHookInfo's Display renders "panicked at <loc>: <message>".
    let location = info
        .location()
        .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
        .unwrap_or_else(|| "<unknown>".to_string());
    render_crash_report_parts(&location, &format!("{info}"), &backtrace.to_string())
}

/// Pure crash-report formatter. Split from [`render_crash_report`] so it can be
/// unit-tested without fabricating a `PanicHookInfo`.
fn render_crash_report_parts(location: &str, info: &str, backtrace: &str) -> String {
    let version = if GIT_DESCRIBE.is_empty() {
        env!("CARGO_PKG_VERSION").to_string()
    } else {
        format!("{} ({GIT_DESCRIBE})", env!("CARGO_PKG_VERSION"))
    };

    format!(
        "scry crash report\n\
         =================\n\
         version: scry {version}\n\
         location: {location}\n\
         \n\
         {info}\n\
         \n\
         backtrace:\n\
         {backtrace}\n"
    )
}

fn unix_seconds_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Install the crash-reporting panic hook.
///
/// Must be called early in `main`, before the TUI is started. The TUI's own
/// hook (installed in `terminal.rs`) takes this one via `take_hook` and calls
/// it *after* restoring the terminal, so the crash file is written with the
/// terminal already back in a sane state. Writing the report is best-effort:
/// any I/O error is swallowed (we are already unwinding) and the previous hook
/// still runs so the panic message reaches the user.
pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Force-capture a backtrace regardless of RUST_BACKTRACE so the crash
        // file is always actionable.
        let backtrace = Backtrace::force_capture();
        if let Some(dir) = state_dir() {
            let path = crash_file_path(&dir, unix_seconds_now(), std::process::id());
            let report = render_crash_report(info, &backtrace);
            if let Ok(mut file) = File::create(&path) {
                let _ = file.write_all(report.as_bytes());
                let _ = file.flush();
                // Tell the user where the report landed. Safe here: the TUI hook
                // that wraps us has already left the alternate screen.
                eprintln!("scry: crash report written to {}", path.display());
            }
        }
        log(LogLevel::Error, "panic", &format!("{info}"));
        previous(info);
    }));
}

// --- minimal file logger -------------------------------------------------

/// Log levels, ordered by increasing verbosity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Error = 0,
    Warn = 1,
    Info = 2,
    Debug = 3,
    Trace = 4,
}

impl LogLevel {
    fn as_str(self) -> &'static str {
        match self {
            LogLevel::Error => "ERROR",
            LogLevel::Warn => "WARN",
            LogLevel::Info => "INFO",
            LogLevel::Debug => "DEBUG",
            LogLevel::Trace => "TRACE",
        }
    }
}

/// What `SCRY_LOG` requested: a verbosity threshold and, optionally, an
/// explicit log file path. Pure result of parsing, for testing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogSpec {
    pub level: LogLevel,
    pub path: Option<PathBuf>,
}

/// Parse the `SCRY_LOG` value.
///
/// Accepted forms (case-insensitive for the level):
/// * a bare level — `error`, `warn`, `info`, `debug`, `trace`
/// * a path — anything containing a path separator or ending in `.log`,
///   which sets the log file and defaults the level to `debug`
/// * `<level>=<path>` or `<level>:<path>` — both
/// * empty / `0` / `off` / `false` — disabled (returns `None`)
pub fn parse_log_spec(raw: &str) -> Option<LogSpec> {
    let raw = raw.trim();
    if raw.is_empty() || matches!(raw.to_ascii_lowercase().as_str(), "0" | "off" | "false") {
        return None;
    }

    // Split on the first '=' or ':' that is not part of a Windows drive letter
    // — we keep it simple and split on '=' only (paths rarely contain '=').
    if let Some((lhs, rhs)) = raw.split_once('=') {
        let level = parse_level(lhs).unwrap_or(LogLevel::Debug);
        let path = (!rhs.trim().is_empty()).then(|| PathBuf::from(rhs.trim()));
        return Some(LogSpec { level, path });
    }

    if let Some(level) = parse_level(raw) {
        return Some(LogSpec { level, path: None });
    }

    // Not a bare level — treat as a path, defaulting to debug verbosity.
    Some(LogSpec {
        level: LogLevel::Debug,
        path: Some(PathBuf::from(raw)),
    })
}

fn parse_level(value: &str) -> Option<LogLevel> {
    match value.trim().to_ascii_lowercase().as_str() {
        "error" => Some(LogLevel::Error),
        "warn" | "warning" => Some(LogLevel::Warn),
        "info" => Some(LogLevel::Info),
        "debug" => Some(LogLevel::Debug),
        "trace" => Some(LogLevel::Trace),
        _ => None,
    }
}

struct Logger {
    level: LogLevel,
    file: Mutex<File>,
}

static LOGGER: OnceLock<Option<Logger>> = OnceLock::new();

/// Initialize file logging from the `SCRY_LOG` env var.
///
/// No-op when `SCRY_LOG` is unset or disabled. When a level/path is requested
/// and the log file can be opened, subsequent [`log`] calls write to it. Logs
/// never go to stderr. Idempotent: only the first call takes effect.
pub fn init_logging() {
    LOGGER.get_or_init(|| {
        let raw = std::env::var("SCRY_LOG").ok()?;
        let spec = parse_log_spec(&raw)?;
        let path = match spec.path {
            Some(path) => path,
            None => state_dir()?.join("scry.log"),
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .ok()?;
        Some(Logger {
            level: spec.level,
            file: Mutex::new(file),
        })
    });
}

/// Emit a log record at `level` for `target`. Dropped when logging is disabled
/// or the level is below the configured threshold. Never writes to stderr.
pub fn log(level: LogLevel, target: &str, message: &str) {
    let Some(Some(logger)) = LOGGER.get() else {
        return;
    };
    if level > logger.level {
        return;
    }
    let line = format!(
        "{} [{}] {}: {}\n",
        unix_seconds_now(),
        level.as_str(),
        target,
        message
    );
    if let Ok(mut file) = logger.file.lock() {
        let _ = file.write_all(line.as_bytes());
        let _ = file.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_dir_base_prefers_absolute_xdg() {
        let base = state_dir_base_from(Some("/var/state"), Some("/home/me"));
        assert_eq!(base, Some(PathBuf::from("/var/state")));
    }

    #[test]
    fn state_dir_base_ignores_relative_xdg_and_uses_home() {
        let base = state_dir_base_from(Some("relative/path"), Some("/home/me"));
        assert_eq!(base, Some(PathBuf::from("/home/me/.local/state")));
    }

    #[test]
    fn state_dir_base_falls_back_to_home() {
        let base = state_dir_base_from(None, Some("/home/me"));
        assert_eq!(base, Some(PathBuf::from("/home/me/.local/state")));
    }

    #[test]
    fn state_dir_base_none_without_home_or_xdg() {
        assert_eq!(state_dir_base_from(None, None), None);
        assert_eq!(state_dir_base_from(None, Some("")), None);
    }

    #[test]
    fn crash_file_path_is_timestamped_and_pid_scoped() {
        let path = crash_file_path(std::path::Path::new("/state/scry"), 1_700_000_000, 4242);
        assert_eq!(path, PathBuf::from("/state/scry/crash-1700000000-4242.log"));
    }

    #[test]
    fn parse_log_spec_disabled_values() {
        assert_eq!(parse_log_spec(""), None);
        assert_eq!(parse_log_spec("  "), None);
        assert_eq!(parse_log_spec("off"), None);
        assert_eq!(parse_log_spec("0"), None);
        assert_eq!(parse_log_spec("FALSE"), None);
    }

    #[test]
    fn parse_log_spec_bare_levels() {
        assert_eq!(
            parse_log_spec("debug"),
            Some(LogSpec {
                level: LogLevel::Debug,
                path: None
            })
        );
        assert_eq!(
            parse_log_spec("INFO"),
            Some(LogSpec {
                level: LogLevel::Info,
                path: None
            })
        );
        assert_eq!(
            parse_log_spec("warning"),
            Some(LogSpec {
                level: LogLevel::Warn,
                path: None
            })
        );
    }

    #[test]
    fn parse_log_spec_bare_path_defaults_to_debug() {
        let spec = parse_log_spec("/tmp/scry.log").unwrap();
        assert_eq!(spec.level, LogLevel::Debug);
        assert_eq!(spec.path, Some(PathBuf::from("/tmp/scry.log")));
    }

    #[test]
    fn parse_log_spec_level_and_path() {
        let spec = parse_log_spec("trace=/var/log/scry.log").unwrap();
        assert_eq!(spec.level, LogLevel::Trace);
        assert_eq!(spec.path, Some(PathBuf::from("/var/log/scry.log")));
    }

    #[test]
    fn log_level_ordering() {
        assert!(LogLevel::Error < LogLevel::Debug);
        assert!(LogLevel::Trace > LogLevel::Info);
    }

    #[test]
    fn render_crash_report_includes_version_location_and_backtrace() {
        let report = render_crash_report_parts(
            "src/foo.rs:12:5",
            "panicked at src/foo.rs:12:5:\nboom",
            "   0: some::frame\n   1: other::frame",
        );
        assert!(report.contains("scry crash report"));
        assert!(report.contains(env!("CARGO_PKG_VERSION")));
        assert!(report.contains("location: src/foo.rs:12:5"));
        assert!(report.contains("boom"));
        assert!(report.contains("backtrace:"));
        assert!(report.contains("some::frame"));
    }
}

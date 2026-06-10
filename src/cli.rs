//! Command-line parsing and validation.
//!
//! Turns raw arguments into [`CliOptions`] (comparison strategy, theme, and
//! feature flags). Also serves the non-interactive `--export-notes` path, which
//! prints stored notes and exits without starting the TUI.

use anyhow::{Result, bail};
use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::Shell;
use std::io;
use std::path::PathBuf;

use crate::model::{StrategyArg, StrategyId, ThemeMode};

const DEFAULT_HEAD_REF: &str = "HEAD";

/// Git revision embedded at build time by `build.rs` (`git describe
/// --always --dirty`). Empty when built outside a git checkout.
const GIT_DESCRIBE: &str = env!("SCRY_GIT_DESCRIBE");

/// Version string shown by `scry --version`.
///
/// `<crate_version> (<git_describe>)` when a git revision is available,
/// otherwise just `<crate_version>`.
const VERSION: &str = if GIT_DESCRIBE.is_empty() {
    env!("CARGO_PKG_VERSION")
} else {
    concat!(
        env!("CARGO_PKG_VERSION"),
        " (",
        env!("SCRY_GIT_DESCRIBE"),
        ")"
    )
};

#[derive(Parser, Debug)]
#[command(
    name = "scry",
    version = VERSION,
    about = "Shows side-by-side file content for a git diff in an interactive terminal UI.",
    after_help = r#"Examples:
  scry
  scry --strategy upstream-ahead
  scry --include-uncommitted
  scry --only-uncommitted
  scry --only-uncommitted --watch
  scry --unified
  scry --tree
  scry --export-notes
  scry --strategy range --base <git-ref> [--head <git-ref>]
  scry --strategy range --base <git-ref> --include-uncommitted
  scry --theme dark
  scry --config ~/.config/scry/config.toml

Key bindings:
  h / left / shift-tab   previous file
  l / right / tab        next file
  j / down-arrow   scroll down
  k / up-arrow     scroll up
  ] / [            next / previous hunk
  ctrl-d           page down
  ctrl-u           page up
  g / home         top of file
  G / end          bottom of file
  mouse wheel      vertical scroll
  shift+wheel      horizontal scroll (hovered pane)
  h-wheel          horizontal scroll (hovered pane)
  /                start in-diff search
  n / N            next / previous search match
  r                toggle reviewed for current file
  s                toggle side-by-side / unified view
  e                toggle the file tree sidebar
  z                toggle folding of unchanged regions
  c                add a note at the visible line (ctrl-n exports all)
  o                open the current file in $EDITOR at the visible line
  y                copy the current file path to the clipboard
  f / t            fuzzy go-to-file (type to filter, enter to jump)
  b                browse commits (recent commits when the range is empty)
  backspace / -    back to the previously selected commit scope
  ?                help overlay (scrolls when taller than the screen)
  R                refresh the diff
  q                quit

Config:
  Reads ~/.config/scry/config.toml or $XDG_CONFIG_HOME/scry/config.toml by default.
  Use [keybindings] entries such as page_down = "J"."#
)]
struct Cli {
    #[arg(long, value_enum)]
    strategy: Option<StrategyArg>,
    #[arg(long)]
    base: Option<String>,
    #[arg(long, default_value = DEFAULT_HEAD_REF)]
    head: String,
    #[arg(long)]
    include_uncommitted: bool,
    #[arg(long)]
    only_uncommitted: bool,
    #[arg(long)]
    watch: bool,
    #[arg(long, short = 'u')]
    unified: bool,
    #[arg(long)]
    tree: bool,
    #[arg(long)]
    no_fold: bool,
    #[arg(long)]
    export_notes: bool,
    #[arg(long, value_enum, default_value_t = ThemeMode::Auto)]
    theme: ThemeMode,
    #[arg(long)]
    config: Option<PathBuf>,
    #[arg(long)]
    no_config: bool,
    /// Optional git pathspecs after `--` that limit the diff to matching paths
    /// (e.g. `scry -- src/ Cargo.toml`).
    #[arg(last = true, value_name = "PATHSPEC")]
    pathspec: Vec<String>,
    // Hidden packaging helpers (shell completions, man page). Marked hidden so
    // they stay out of `--help`; consumed before the TUI launches. No doc
    // comment: a doc comment here (or on the enum) would override the
    // top-level `about` text in `--help`.
    #[command(subcommand)]
    generate: Option<GenerateCommand>,
}

// Hidden subcommands that emit packaging artifacts to stdout and exit. Used by
// cargo-dist / Homebrew packaging to produce shell completions and a man page
// from the live `Cli` definition, so they never drift from the actual flag set.
// Deliberately no doc comments — clap would surface them in `scry --help`.
#[derive(Subcommand, Debug)]
enum GenerateCommand {
    #[command(hide = true)]
    GenerateCompletions {
        // Target shell (bash, zsh, fish, powershell, elvish).
        shell: Shell,
    },
    #[command(hide = true)]
    GenerateMan,
}

#[derive(Clone, Debug)]
pub(crate) struct CliOptions {
    pub(crate) strategy_id: StrategyId,
    pub(crate) base_ref: Option<String>,
    pub(crate) head_ref: String,
    pub(crate) include_uncommitted: bool,
    pub(crate) only_uncommitted: bool,
    pub(crate) watch: bool,
    pub(crate) unified: bool,
    pub(crate) tree: bool,
    pub(crate) no_fold: bool,
    pub(crate) export_notes: bool,
    pub(crate) theme_mode: ThemeMode,
    pub(crate) config_path: Option<PathBuf>,
    pub(crate) no_config: bool,
    pub(crate) pathspec: Vec<String>,
}

impl TryFrom<Cli> for CliOptions {
    type Error = anyhow::Error;

    fn try_from(value: Cli) -> Result<Self> {
        let strategy_explicitly_set = value.strategy.is_some();
        let strategy_id = match value.strategy {
            Some(strategy) => StrategyId::from(strategy),
            None => {
                if value.base.is_some() {
                    StrategyId::Range
                } else {
                    StrategyId::UpstreamAhead
                }
            }
        };

        if strategy_id == StrategyId::Range && value.base.is_none() {
            bail!("--strategy range requires --base <git-ref>");
        }

        if strategy_explicitly_set
            && strategy_id == StrategyId::UpstreamAhead
            && value.base.is_some()
        {
            bail!("--base can only be used with --strategy range");
        }

        if value.only_uncommitted {
            if strategy_explicitly_set {
                bail!("--only-uncommitted cannot be combined with --strategy");
            }
            if value.base.is_some() {
                bail!("--only-uncommitted cannot be combined with --base");
            }
            if value.head != DEFAULT_HEAD_REF {
                bail!("--only-uncommitted cannot be combined with --head");
            }
            if value.include_uncommitted {
                bail!("--only-uncommitted cannot be combined with --include-uncommitted");
            }
        }

        if value.include_uncommitted && value.head != DEFAULT_HEAD_REF {
            bail!("--include-uncommitted currently requires --head HEAD");
        }

        if value.no_config && value.config.is_some() {
            bail!("--config cannot be combined with --no-config");
        }

        Ok(Self {
            strategy_id,
            base_ref: value.base,
            head_ref: value.head,
            include_uncommitted: value.include_uncommitted,
            only_uncommitted: value.only_uncommitted,
            watch: value.watch,
            unified: value.unified,
            tree: value.tree,
            no_fold: value.no_fold,
            export_notes: value.export_notes,
            theme_mode: value.theme,
            config_path: value.config,
            no_config: value.no_config,
            pathspec: value.pathspec,
        })
    }
}

pub(crate) fn parse_cli_options() -> Result<CliOptions> {
    let cli = Cli::parse();
    CliOptions::try_from(cli)
}

/// Handle the hidden packaging subcommands (`generate-completions`,
/// `generate-man`) if present, writing the artifact to stdout.
///
/// Returns `Ok(true)` when a generate subcommand was handled and the caller
/// should exit before launching the TUI, `Ok(false)` otherwise. Parses argv
/// directly so it can run before any of the interactive setup in
/// [`crate::run`].
pub fn handle_generate_command() -> Result<bool> {
    match Cli::parse().generate {
        Some(GenerateCommand::GenerateCompletions { shell }) => {
            let mut command = Cli::command();
            let bin_name = command.get_name().to_string();
            clap_complete::generate(shell, &mut command, bin_name, &mut io::stdout());
            Ok(true)
        }
        Some(GenerateCommand::GenerateMan) => {
            clap_mangen::Man::new(Cli::command()).render(&mut io::stdout())?;
            Ok(true)
        }
        None => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_cli() -> Cli {
        Cli {
            strategy: None,
            base: None,
            head: DEFAULT_HEAD_REF.to_string(),
            include_uncommitted: false,
            only_uncommitted: false,
            watch: false,
            unified: false,
            tree: false,
            no_fold: false,
            export_notes: false,
            theme: ThemeMode::Auto,
            config: None,
            no_config: false,
            pathspec: Vec::new(),
            generate: None,
        }
    }

    #[test]
    fn only_uncommitted_sets_flag_on_options() {
        let mut cli = base_cli();
        cli.only_uncommitted = true;

        let options = CliOptions::try_from(cli).expect("cli options should parse");

        assert!(options.only_uncommitted);
        assert!(!options.include_uncommitted);
    }

    #[test]
    fn watch_flag_sets_option() {
        let mut cli = base_cli();
        cli.watch = true;
        cli.only_uncommitted = true;

        let options = CliOptions::try_from(cli).expect("cli options should parse");

        assert!(options.watch);
    }

    #[test]
    fn only_uncommitted_rejects_strategy() {
        let mut cli = base_cli();
        cli.only_uncommitted = true;
        cli.strategy = Some(StrategyArg::Range);
        cli.base = Some("origin/main".to_string());

        let error = CliOptions::try_from(cli).expect_err("strategy should be rejected");
        assert!(
            error
                .to_string()
                .contains("--only-uncommitted cannot be combined with --strategy")
        );
    }

    #[test]
    fn only_uncommitted_rejects_head_override() {
        let mut cli = base_cli();
        cli.only_uncommitted = true;
        cli.head = "HEAD~1".to_string();

        let error = CliOptions::try_from(cli).expect_err("head override should be rejected");
        assert!(
            error
                .to_string()
                .contains("--only-uncommitted cannot be combined with --head")
        );
    }

    #[test]
    fn rejects_config_path_with_no_config() {
        let mut cli = base_cli();
        cli.config = Some(PathBuf::from("config.toml"));
        cli.no_config = true;

        let error = CliOptions::try_from(cli).expect_err("config options should be rejected");
        assert!(
            error
                .to_string()
                .contains("--config cannot be combined with --no-config")
        );
    }

    #[test]
    fn pathspec_defaults_to_empty() {
        let options = CliOptions::try_from(base_cli()).expect("cli options should parse");
        assert!(options.pathspec.is_empty());
    }

    #[test]
    fn pathspec_collects_trailing_args_after_separator() {
        let cli = Cli::try_parse_from(["scry", "--", "src/", "Cargo.toml"])
            .expect("trailing pathspec should parse");
        let options = CliOptions::try_from(cli).expect("cli options should parse");

        assert_eq!(
            options.pathspec,
            vec!["src/".to_string(), "Cargo.toml".to_string()]
        );
    }

    #[test]
    fn pathspec_combines_with_flags() {
        let cli = Cli::try_parse_from(["scry", "--unified", "--", "src/cli.rs"])
            .expect("flags plus pathspec should parse");
        let options = CliOptions::try_from(cli).expect("cli options should parse");

        assert!(options.unified);
        assert_eq!(options.pathspec, vec!["src/cli.rs".to_string()]);
    }

    #[test]
    fn bare_invocation_has_no_generate_subcommand() {
        let cli = Cli::try_parse_from(["scry"]).expect("bare invocation should parse");
        assert!(cli.generate.is_none());
    }

    #[test]
    fn generate_completions_parses_shell() {
        let cli = Cli::try_parse_from(["scry", "generate-completions", "zsh"])
            .expect("generate-completions should parse");
        assert!(matches!(
            cli.generate,
            Some(GenerateCommand::GenerateCompletions { shell: Shell::Zsh })
        ));
    }

    #[test]
    fn generate_man_parses() {
        let cli = Cli::try_parse_from(["scry", "generate-man"]).expect("generate-man should parse");
        assert!(matches!(cli.generate, Some(GenerateCommand::GenerateMan)));
    }

    #[test]
    fn the_cli_definition_is_valid() {
        // Catches clap derive misconfiguration (conflicting args, bad subcommand
        // wiring) at test time rather than first runtime invocation.
        Cli::command().debug_assert();
    }
}

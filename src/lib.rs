//! `scry` — an interactive TUI for reviewing git diffs.
//!
//! [`run`] wires the one-directional pipeline together: parse CLI → resolve the
//! comparison (`git`) → build file views (`diff`) → run the event loop
//! (`terminal`) → draw frames (`render`). It also constructs the rebuild and
//! re-resolve closures that watch mode uses to refresh from the working tree.
//! See `docs/architecture.md` for the full module map.

mod app;
mod cli;
mod config;
mod coords;
mod diagnostics;
mod diff;
mod fold;
mod git;
mod highlight;
mod model;
mod note;
mod render;
mod review;
mod session;
mod syntax;
mod syntree;
mod terminal;
mod text;
mod tree;

use anyhow::{Context, Result};

pub use crate::cli::handle_generate_command;
pub use crate::diagnostics::{init_logging, install_panic_hook};

use crate::{
    app::ViewPrefs,
    cli::parse_cli_options,
    config::KeyBindings,
    diff::{build_file_views, get_diff_file_descriptors},
    git::{get_repository_root, resolve_comparison},
    model::{ResolvedComparison, StrategyId, ViewMode},
    note::NoteStore,
    render::{SplitPercent, TreeWidth, set_theme_mode_override},
    review::ReviewStore,
    terminal::{InteractiveReview, start_interactive_review},
};

/// Resolve the comparison from CLI options, including the uncommitted-mode
/// summary adjustments. Also used by watch mode to detect that the refs have
/// moved (branch switch, new commits) since startup.
fn resolve_full_comparison(
    repository_root: &std::path::Path,
    options: &crate::cli::CliOptions,
) -> Result<ResolvedComparison> {
    let resolved_comparison = resolve_comparison(repository_root, options)?;
    Ok(if options.include_uncommitted {
        let mut details = resolved_comparison.details.clone();
        details.push("uncommitted: included".to_string());
        ResolvedComparison {
            summary: format!("{}..WORKTREE", resolved_comparison.base_ref),
            details,
            includes_uncommitted: true,
            ..resolved_comparison
        }
    } else {
        resolved_comparison
    })
}

pub fn run() -> Result<()> {
    let options = parse_cli_options()?;
    set_theme_mode_override(options.theme_mode);
    let (keybindings, ui_config) =
        KeyBindings::load(options.config_path.as_deref(), options.no_config)?;

    let current_directory = std::env::current_dir().context("failed to read current directory")?;
    let repository_root = get_repository_root(&current_directory)?;
    let comparison = resolve_full_comparison(&repository_root, &options)?;

    if comparison.strategy_id == StrategyId::UpstreamAhead
        && !comparison.includes_uncommitted
        && comparison.ahead_count.is_some_and(|ahead| ahead == 0)
    {
        println!("No local commits ahead of {}.", comparison.base_ref);
        return Ok(());
    }

    if options.export_notes {
        let note_store = NoteStore::load(&repository_root, &comparison)?;
        print!("{}", note_store.export_text());
        return Ok(());
    }

    let descriptors = get_diff_file_descriptors(&repository_root, &comparison)?;
    if descriptors.is_empty() && !options.watch {
        println!("No changed files found for {}.", comparison.summary);
        return Ok(());
    }

    let file_views = build_file_views(&repository_root, &comparison, &descriptors);
    let review_store = ReviewStore::load(&repository_root, &comparison)?;
    let note_store = NoteStore::load(&repository_root, &comparison)?;

    let rebuild_root = repository_root.clone();
    let rebuild = move |target: &ResolvedComparison| {
        let descriptors = get_diff_file_descriptors(&rebuild_root, target)?;
        Ok(build_file_views(&rebuild_root, target, &descriptors))
    };

    let reresolve_root = repository_root.clone();
    let reresolve_options = options.clone();
    let reresolve = move || resolve_full_comparison(&reresolve_root, &reresolve_options);

    // CLI flags override [ui] config defaults.
    let watch = options.watch || ui_config.watch.unwrap_or(false);
    let watch_root = watch.then(|| repository_root.clone());
    let view_mode = if options.unified || ui_config.unified.unwrap_or(false) {
        ViewMode::Unified
    } else {
        ViewMode::SideBySide
    };
    let prefs = ViewPrefs {
        view_mode,
        show_file_tree: options.tree || ui_config.tree.unwrap_or(false),
        fold_unchanged: if options.no_fold {
            false
        } else {
            ui_config.fold.unwrap_or(true)
        },
        tree_width: ui_config.tree_width.map(TreeWidth::new).unwrap_or_default(),
        split_percent: ui_config
            .split_percent
            .map(SplitPercent::new)
            .unwrap_or_default(),
        show_log: false,
    };
    start_interactive_review(InteractiveReview {
        files: file_views,
        comparison: &comparison,
        review_store,
        note_store,
        keybindings,
        repo_root: &repository_root,
        watch_root,
        rebuild: &rebuild,
        reresolve: &reresolve,
        prefs,
    })
}

# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `[theme]` config section: per-field color overrides (hex or named ANSI) on top
  of the resolved dark/light theme.
- Colorblind diff palette (`SCRY_COLORBLIND=1`), `NO_COLOR` support, and a
  256-color quantized fallback with `SCRY_COLOR=256|truecolor|none` override.
- `Y` copies the focused hunk's diff and `ctrl-y` the whole-file diff to the
  clipboard.
- `scry -- <pathspec>` limits the review and the comparison cache to matching
  paths.
- Multi-key bindings (`next_file = ["l", "right", "tab"]`) and a `"none"`/`[]`
  unbind sentinel.
- Hidden `generate-completions <shell>` and `generate-man` subcommands.
- Session memory: reopening the same comparison restores the current file and
  scroll position (under `.git/scry/`).
- A 1-column scrollbar thumb on the body, file tree, and help overlay; the body
  thumb is draggable.
- Crash reports (build-stamped, terminal-restoring panic hook) and `SCRY_LOG`
  file logging to the XDG state dir.
- `Esc` clears an applied search in normal mode.
- Build provenance: `--version` and the footer show the git describe hash.
- Release tooling: cargo-dist prebuilt binaries + installers, `cargo-deny`,
  Dependabot, a macOS CI leg, and a thin-LTO release profile.

### Changed

- Config parsing moved to `toml` + `serde` with `deny_unknown_fields`: a
  misspelled section, key, or color is now a hard error instead of being
  silently ignored.
- Diff rebuilds (refresh, commit-pick, scope-back) run on a worker thread with a
  footer spinner so the UI no longer freezes; refresh failures surface to the
  footer and the watch debounce backs off exponentially.
- Mouse wheel/clicks now respect open overlays instead of mutating hidden body
  state underneath them.
- The view-mode toggle (`s`) keeps the scroll position anchored.
- Light theme: readable selected rows and higher-contrast chrome.
- `COLORFGBG` background color 8 (dark grey) is now classified as dark.
- Top-level errors print the full source chain.

## [0.1.0] - 2026-06-10

Initial release of scry, an interactive TUI for reviewing git diffs.

### Added

- Side-by-side and unified diff views with syntax highlighting and word-level
  change emphasis.
- Watch mode: the diff refreshes as files change and re-resolves the comparison
  when refs move.
- Folding of long unchanged runs, with per-fold expansion.
- File tree sidebar grouped by directory, with fuzzy go-to-file.
- Per-file review marks, persisted under `.git/scry/reviewed/` and stable across
  renames; files that change after being reviewed are flagged.
- Per-line notes under `.git/scry/notes/`, exportable as `path:line: text`.
- Commit scoping: browse recent commits and scope the diff to a single commit
  (`parent..commit`), with scope-back navigation (backspace / `-`).
- Recent-commit picker in the empty state when there is nothing to diff.
- Teal-accented UI with a theme-aware diff palette.
- Scrollable help overlay listing all keybindings.
- Configurable keybindings and persistent UI defaults via
  `~/.config/scry/config.toml`; `SCRY_EDITOR` / `SCRY_THEME` environment
  overrides.
- Comparison strategies: upstream-ahead (default), explicit range
  (`--base`/`--head`), and only-uncommitted, with optional
  `--include-uncommitted`.

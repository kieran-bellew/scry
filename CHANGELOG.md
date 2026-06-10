# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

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

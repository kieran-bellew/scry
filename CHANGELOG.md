# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.2](https://github.com/kieran-bellew/scry/compare/v0.1.1...v0.1.2) - 2026-06-11

### Added

- *(tree)* nucleo-scored fuzzy go-to-file with match highlighting — relevance
  ranking (prefix/word-boundary/camelCase bonuses) and bolded matched chars.
- *(outline)* toggleable tree-sitter code outline (`O`): functions/structs/etc.
  for rust, python, javascript, typescript, go — navigate and jump to a symbol;
  unsupported file types show a clear hint.

### Fixed

- *(terminal)* git-aware watch classification + `index.lock`-gated rebuilds, and
  `GIT_OPTIONAL_LOCKS=0`/`diff.autoRefreshIndex=false` on git subprocesses — a
  commit now reliably triggers exactly one refresh (no more FSEvents flakiness),
  and scry's own diffs no longer self-trigger the watcher.

## [0.1.1](https://github.com/kieran-bellew/scry/compare/v0.1.0...v0.1.1) - 2026-06-11

### Added

- *(config)* table-driven help text + bindable clear_search action
- *(render)* clearer commit-range styling with an accent left-bar
- *(git)* scope the diff to a range of commits in the browser
- *(diff)* better intra-line emphasis via Histogram

### Fixed

- *(search)* match the unpadded window so highlights skip trailing pad
- *(search)* index matches in rendered-row space, not file-line space
- *(terminal)* don't drain input on watch/manual refresh
- *(terminal)* reset watch debounce on fresh activity
- *(app)* commit browser opens on first commit so Space marks immediately
- *(terminal)* track HEAD in the commit-browser baseline on re-resolve
- *(app)* scroll the file tree independently of the selection
- *(app)* scroll the file tree with the mouse wheel

### Other

- *(fold)* remove speculative dead-code (straddle/block-bounds queries)
- feat/live-update-tests
- feat/commit-range
- *(coords)* distinct RawLine/DisplayRow newtypes at the fold seam
- feat/regex-search
- feat/fold-rangemap
- document release-plz automated versioning flow in CLAUDE.md
- add release-plz for automated version bumps + changelog
- make doc references clickable links (were inline code)
- note cargo-dist release.yml ownership and dependabot policy in CLAUDE.md
- bump actions/checkout from 4 to 6 ([#2](https://github.com/kieran-bellew/scry/pull/2))

## [0.1.0] - 2026-06-10

Initial public release of scry, an interactive TUI for reviewing git diffs.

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
- Session memory: reopening the same comparison restores the current file and
  scroll position (under `.git/scry/`).
- Comparison strategies: upstream-ahead (default), explicit range
  (`--base`/`--head`), and only-uncommitted, with optional
  `--include-uncommitted`.
- `scry -- <pathspec>` limits the review and the comparison cache to matching
  paths.
- `Y` copies the focused hunk's diff and `ctrl-y` the whole-file diff to the
  clipboard; `Esc` clears an applied search in normal mode.
- A 1-column scrollbar thumb on the body, file tree, and help overlay; the body
  thumb is draggable.
- Theme-aware UI with dark/light variants, a `[theme]` config section for
  per-field color overrides (hex or named ANSI), a colorblind diff palette
  (`SCRY_COLORBLIND=1`), `NO_COLOR` support, and a 256-color quantized fallback
  (`SCRY_COLOR=256|truecolor|none`).
- Scrollable help overlay listing all keybindings.
- Configurable keybindings and persistent UI defaults via
  `~/.config/scry/config.toml` (`toml` + `serde`, `deny_unknown_fields`), with
  multi-key bindings (`next_file = ["l", "right", "tab"]`) and a `"none"`/`[]`
  unbind sentinel; `SCRY_EDITOR` / `SCRY_THEME` environment overrides.
- Diff rebuilds (refresh, commit-pick, scope-back) run on a worker thread with a
  footer spinner so the UI stays interactive; refresh failures surface to the
  footer and the watch debounce backs off exponentially.
- Crash reports (build-stamped, terminal-restoring panic hook) and `SCRY_LOG`
  file logging to the XDG state dir.
- Hidden `generate-completions <shell>` and `generate-man` subcommands; build
  provenance (`--version` and the footer show the git describe hash).
- Release tooling: cargo-dist prebuilt binaries + installers, `cargo-deny`,
  Dependabot, a macOS CI leg, and a thin-LTO release profile.

# CLAUDE.md

Guidance for Claude Code working in this repository.

## Overview

`scry` is an interactive TUI for reviewing git diffs side-by-side (or unified): watch mode that
re-resolves the comparison as refs move, folding of unchanged runs, a directory-grouped file tree
sidebar, per-file review marks, per-line notes (exportable as `path:line: text`), and commit
scoping (browse recent commits and diff `parent..commit`). Rust, edition 2024; ratatui + crossterm,
syntect highlighting, notify watcher, rayon-parallel diff builds, `similar` word diffs, clap CLI.

## Build & test

```bash
just check     # full local gate = cargo fmt --all --check && cargo clippy --all-targets -- -D warnings && cargo test
just install   # cargo install --path . --force (rebuild the installed binary)
cargo test     # tests only
just run -- <args>  # run from source against the current repo
```

**Every change must pass fmt + clippy `-D warnings` + tests** — CI enforces the same gate as
`just check`. Run it before declaring work done.

## Architecture

`docs/architecture.md` is the module map — read it before structural changes. One-line summary:
`cli` (args) → `git` (resolve comparison) → `diff` (build `DiffFileView`s, batched git + rayon) →
`model` (shared types) → `terminal`/`app` (event loop + state) → `render` (frame). The
`ReviewSession` event loop lives in `terminal.rs`; `app.rs` holds the `AppState` state machine
whose `dispatch_action` returns an `Effect` for the event loop to carry out;
`render/mod.rs::render_frame(&AppState, files, RenderCtx)` is a pure function of state.

## Conventions & invariants

- **Illegal states unrepresentable.** Mutually-exclusive UI state is enums (`InputMode`:
  Normal/Search/Goto/Note each owning its buffer; `Modal`: None/Help/Commits) and constrained
  newtypes (`SearchMatches` only constructed non-empty; `TreeWidth`/`SplitPercent` clamp on
  construction). Extend these rather than adding boolean flags.
- **`LineNumber` is a 1-based newtype**; display-row indices are 0-based `usize`. Never mix them.
- **The display-row memo (`Caches`, `Rc`-shared) must be reused**, not rebuilt — the keypress
  handler and renderer share the same build, keyed by file/view/fold/generation.
- **`fold.rs` owns the display-row ↔ raw-line mapping; `text.rs` owns column/char width math.**
  Never inline those conversions in `render/mod.rs`/`app.rs` — search and hunk navigation must resolve
  through `fold.rs`, and all horizontal math through `text.rs` (CJK/emoji widths).
- **Render snapshot tests** (`render/mod.rs` tests, `assert_fills_terminal`) assert every line pads to
  the exact terminal width — layout changes that under-fill a line will fail them.
- **Bundled grammar names are load-bearing.** Syntaxes in `assets/syntaxes/` are named
  `"X (scry)"` (e.g. `"TSX (scry)"`, `"Dotenv (scry)"`) and those literals are matched in
  `src/diff.rs` and its tests — keep them in sync.
- `render` is pure: nothing downstream of `model` mutates git state.

## Adding a keybinding / action

1. `config.rs` — add an `Action` variant and its row in the `const ACTIONS` table
   (name, default keys, help); the exhaustive match makes a missing row a compile error.
2. `app.rs` — handle it in a `dispatch_action` arm (return an `Effect` if the event loop must act).
3. `render/mod.rs` — add the help-overlay entry.
4. Document it in the README keymap.

## Persistence & environment

- Review marks: `.git/scry/reviewed/` (keyed by comparison scope + content hash, rename-stable).
- Notes: `.git/scry/notes/`.
- Session: `.git/scry/` current-file + scroll restore, keyed by comparison scope (`session.rs`).
- Config: `~/.config/scry/config.toml` (or `$XDG_CONFIG_HOME/scry/config.toml`), parsed with
  `toml` + `serde` `deny_unknown_fields` (misspelled keys/sections error) — `[ui]` defaults
  overridden by CLI flags, `[keybindings]` per-action overrides (arrays + `"none"`/`[]` unbind),
  `[theme]` per-field color overrides.
- Crash reports + `SCRY_LOG` file logging live in `diagnostics.rs` (XDG state dir, never stderr).
- Env: `SCRY_EDITOR` (open-in-editor, read in `terminal.rs`), `SCRY_THEME` (highlight theme),
  `SCRY_COLORBLIND` (blue/orange palette), `NO_COLOR` / `SCRY_COLOR` (color-depth, `render/theme.rs`),
  `SCRY_LOG` (file logging level/path).

## Commits & docs

Conventional-commit prefixes (`feat:` / `fix:` / `chore:` / `docs:`); see `CONTRIBUTING.md`.
Update `docs/architecture.md` and the README when behavior or structure changes.

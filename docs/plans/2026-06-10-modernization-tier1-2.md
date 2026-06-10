# scry modernization — Tier 1 + 2 parallel implementation plan

Source: the 5-agent modernization review (verdict + tiered roadmap). Tier 3
(staging, line-wrapping, crates.io publish) is **deferred** — see the bottom.

## Parallelization model

The conflict surface is **file ownership**, not task count. Five lanes own
disjoint files, so each can run as its own agent in a git worktree and merge
cleanly. Work serializes *within* a lane (same file), runs *concurrently*
across lanes. A small number of real cross-lane edges are called out as
**gates** and run in a convergence pass after their dependency lands.

| Lane | Owns | Theme |
|------|------|-------|
| **A — Dist/tooling** | `build.rs`, `.github/**`, `install.sh`, `Cargo.toml` (profile/metadata), `deny.toml` | release + CI + provenance |
| **B — Config** | `config.rs`, `cli.rs` | toml migration, bindings, pathspec |
| **C — Visual/theme** | `render.rs`, `highlight.rs`, new `render/theme.rs`, `render/layout.rs` | UiTheme keystone, palettes, scrollbar |
| **D — State/loop** | `app.rs`, `terminal.rs`, `main.rs`, new `session.rs` (persistence) | errors, search, copy, worker-thread rebuild |
| **E — Tests** | `git.rs`/`diff.rs` test modules, `tests/` | real-git integration coverage |

**Shared file caveat:** `Cargo.toml` dep table is appended by A (dist crates),
B (toml/serde), E (tempfile dev-dep). Each lane edits only its own dep lines;
resolve at merge (trivial, additive). Designate Lane A as `Cargo.toml` tie-break
owner.

**Per-item gate (every commit):** `just check` (fmt --check + clippy -D warnings
+ test) green; one commit per item (conventional prefix); `just install` after
any user-visible change. Render-touching items must keep the `assert_fills_terminal`
snapshot tests passing (exact-width invariant).

---

## Lane A — Distribution & tooling

- **A1. Version provenance** [S] — `build.rs` emits `git describe --always --dirty`
  into a compile env var; clap `version` and the footer (gate G2) show
  `0.1.0 (abc1234)`. Files: `build.rs`, `cli.rs`. *Prereq for A3, C4, D7.*
- **A2. CI + dependency hygiene** [S] — add a macOS test leg to `ci.yml` (FSEvents
  watch path is never exercised today), `cargo-deny` + `deny.toml` (explicit
  `yaml-rust` advisory ignore), `dependabot.yml` (cargo + actions), `rust-version`
  in `Cargo.toml`. Config-only.
- **A3. Release pipeline** [M] — `cargo-dist` (prebuilt darwin/linux, curl|sh
  installer, Homebrew tap), `clap_complete` shell completions + `clap_mangen` man
  page generated from `Cli::command()`, `[profile.release]` (thin LTO, debug=1).
  **Dep: A1.**

## Lane B — Config

- **B1. Action metadata table** [S] — collapse the 4 hand-synced `Action` lists
  (enum, defaults, `parse_action`, `KEYBINDABLE_ACTIONS`) into one `const` table
  (name, default keys, help text) + exhaustive match. Kills the silent
  dead-action failure mode. **Do first** — shrinks every later config edit.
- **B2. toml + serde config** [M] — replace the hand-rolled parser with `toml` +
  `serde` (`deny_unknown_fields` → misspelled `[section]`/keys now error), keeping
  the domain key-binding micro-parser. Adds `toml`/`serde` to `Cargo.toml`.
  **Dep: B1.** Fixes: silently-ignored sections, unbalanced-quote acceptance.
- **B3. Multi-key bindings + unbind** [S] — `next_file = ["l","right","tab"]`
  arrays and a `"none"`/`[]` unbind sentinel (falls out of B2). **Dep: B2.**
- **B4. Pathspec argument** [S] — `scry -- <pathspec>` threaded into both git
  invocations (they accept pathspecs natively) and the comparison scope key.
  Files: `cli.rs`, + small `git.rs`/`diff.rs` reads (coordinate w/ E).
- **B5. `[theme]` config section** [M] — user-defined colors over the UiTheme.
  **Gate G1: needs B2 AND C2.**

## Lane C — Visual / theme

- **C1. COLORFGBG fix** [S] — classify background index 8 (dark grey) as dark;
  currently flips the whole palette wrong. **Do first**, isolated.
- **C2. UiTheme struct** [M] — **keystone.** Promote `DiffPalette` into a full
  semantic `UiTheme` (chrome, accent, selected_bg, status, search, gutter, diff)
  with dark/light variants resolved once via `LazyLock`, replacing every fixed
  `COLOR_*` chrome constant. Fixes the half-finished light theme (unreadable
  selected rows, low-contrast status). **Unblocks C3, B5.**
- **C3. Theme follow-ons** [M] — blue/orange colorblind diff palette (side-by-side
  is red/green-only today), `NO_COLOR` + 256-color quantized fallback, focused-hunk
  row wash. **Dep: C2.**
- **C4. Footer/legend polish** [S] — styled key legend (accent keys / dim labels),
  "N matches in M files" search indicator, build hash in the version tag.
  **Gate G2: build hash needs A1.**
- **C5. Scrollbar thumb** [M] — 1-column thumb glyph on body + tree + help overlay
  from `clamped_scroll_offset/max_scroll` (stays in the single-Paragraph model).
  Mouse-drag column reuses `DragTarget` — pairs with **D8**.
- **C6. `render/layout.rs` extraction** [M] — pull `FrameLayout` geometry +
  clamped newtypes into a submodule to break the app↔render cycle. Enables
  TestBackend session tests and (deferred) line-wrapping. Mechanical.

## Lane D — State & event loop

- **D1. Full error chain** [S] — `main.rs` `{error}` → `{error:#}`. Restores
  config/git context discarded at the only top-level diagnostic. **Do first**, isolated.
- **D2. Esc clears applied search** [S] — Normal-mode Esc clears `search.query` +
  matches + notice; optional bindable `clear_search` action (via B1 table).
- **D3. View-toggle scroll anchoring** [S] — `toggle_view_mode` re-anchors scroll
  to the same content (reuse the existing `toggle_folds` recipe).
- **D4. Copy hunk / file diff** [S] — `Y` focused hunk, `ctrl-y` whole-file diff
  to clipboard (plumbing + `focused_hunk_lines` already exist). Builds the
  **hunk-text reconstruction** that deferred staging reuses.
- **D5. Watch-failure surfacing + backoff** [S] — refresh errors to the footer
  notice (not just the closed log) + force redraw; exponential debounce backoff
  (cap ~30s, reset on success) instead of 600ms-forever. Ship the interim
  "rebuilding…" notice here too.
- **D6. Session persistence** [S] — restore current file + scroll on reopen, keyed
  by the existing comparison scope; tiny store under `.git/scry/`, graceful fallback.
- **D7. Crash file + SCRY_LOG** [M] — panic hook force-captures a backtrace to a
  crash file; `SCRY_LOG` file logging to the XDG state dir (never stderr).
  **Gate G3: stamp with A1's build hash.**
- **D8. Mouse-aware modals** [M] — `handle_mouse` branches on `app.modal`: wheel
  scrolls the overlay, click picks a commit / closes; swallow body events under
  overlays (today they mutate hidden state — a correctness bug). Pairs with **C5**.
- **D9. `apply_effect` extraction** [M] — pull the Effect-handling match out of
  `ReviewSession::run` so `run()` is pure scheduling. **Before D10** (same loop).
- **D10. Worker-thread rebuild** [M] — **highest-impact UX defect.** Move diff
  rebuilds (refresh / commit-pick / scope-back / startup) onto a worker thread
  (mpsc result channel mirroring the watcher), footer spinner while pending, drain
  stale queued input, keep old views scrollable until new arrive. **Dep: D9;
  smoother after C6.**

## Lane E — Tests

- **E1. Temp-repo integration tests** [M] — `#[cfg(test)]` with `tempfile`
  dev-dep: upstream-ahead resolution, renames, untracked files, root commit,
  C-quoted paths. The riskiest untested surface (all 148 tests run on canned
  strings). No lib/bin split — in-module tests get private access. Independent;
  start anytime.

---

## Cross-lane gates (convergence pass)

Run these only after both endpoints land:

- **G1** B5 `[theme]` ⟸ B2 (toml) + C2 (UiTheme)
- **G2** C4 build-hash footer ⟸ A1
- **G3** D7 crash stamping ⟸ A1
- **G4** A3 cargo-dist ⟸ A1
- **G5** D10 worker rebuild ⟸ D9 (and ideally C6)

## Suggested execution

1. **Kickoff (parallel):** A1, A2, B1, C1, C2, D1, D2, E1 — five agents, disjoint
   files, no cross-lane deps (B1 before B2; C1 before C2 within their lanes).
2. **Mid (parallel):** A3, B2→B3→B4, C3, C4, C5, C6, D3, D4, D5, D6, D8, D9.
3. **Convergence:** B5, D7, D10, plus Cargo.toml dep-merge reconciliation.

Each agent owns one lane end-to-end in a worktree; merge per lane as it greens.
Estimated: Tier 1 ≈ 10×S (a day), Tier 2 ≈ 10×(M) (the bulk; C2 + D10 are the
two that gate the most downstream value — prioritize them).

---

## Deferred — Tier 3 (do not start without a product decision)

- **Staging integration** (status → file → hunk via `git apply --cached`) — biggest
  gap vs lazygit/gitui, but a product-identity decision (scry self-describes as
  read-only review). Reuses D4's hunk-text reconstruction. Decide direction first.
- **Line-wrapping toggle** — breaks the 1-raw-line=1-display-row assumption;
  sequence after C6 (layout extraction) + D3 (anchoring).
- **crates.io publish** — after A3 and tagged releases, so the first published
  config/theme format isn't immediately obsoleted by B2/C2.

## Rejected (from the review — not in scope)

Pager mode, difftastic-style structural diff, blame, dedicated stats view,
per-hunk review marks, lib/bin split, ratatui-widget rendering migration,
benchmarks, CJK ambiguous-width glyphs, `gh pr` integration. (Reasons in the
review output.)

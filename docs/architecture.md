# scry Architecture

`scry` is an interactive TUI for reviewing git diffs. It is organised into
small, single-responsibility modules so that git plumbing, diff modelling,
rendering, and terminal input can evolve independently. Data flows in one
direction — git → model → render — and all terminal state lives in a single
`AppState`.

## Pipeline at a glance

```text
cli ──▶ git ───────▶ diff ──────▶ model ──▶ terminal ──▶ render
(args)  (resolve     (descriptors  (DiffFile   (event      (frame)
        comparison)   + views)      View)       loop)
                                       ▲            │
                          highlight ───┘            ├── app   (state transitions)
                          syntax  ────┘             ├── fold  (display rows)
                                                    ├── tree  (sidebar rows)
                                                    ├── review / note (persistence)
                                                    └── text  (width math)
```

1. **`cli`** parses arguments into `CliOptions` (strategy, theme, flags).
2. **`git`** resolves those options into a `ResolvedComparison` (base/head
   commits + content sources) using one of the comparison strategies.
3. **`diff`** discovers the changed-file descriptors and builds one
   `DiffFileView` per file — in parallel (rayon), with git calls batched.
4. **`terminal`** owns the event loop: it draws frames, handles input via
   `app`, watches the filesystem, and re-resolves/rebuilds on refresh.
5. **`render`** turns the active `DiffFileView` + `AppState` into a ratatui
   frame, pulling syntax spans from the `highlight` cache.

## Module map

### Entry & orchestration

- **`src/main.rs`** — binary entrypoint; installs the crash-file panic hook and
  `SCRY_LOG` file logging, handles the hidden `generate-completions`/`generate-man`
  subcommands, then runs the pipeline, printing the full error chain (`{error:#}`)
  and setting the exit code.
- **`src/lib.rs`** — `run()`: wires the pipeline together. Parses CLI, resolves
  the comparison, builds the rebuild/re-resolve closures used by watch mode, and
  hands control to the terminal layer. `resolve_full_comparison()` is factored
  out so watch-mode refreshes can re-resolve from scratch.
- **`src/cli.rs`** — clap definitions; validates flags into `CliOptions`
  (also handles `--export-notes`, which prints notes and exits without a TUI, the
  trailing `-- <pathspec>` argument, and the hidden completion/man generators).

### Git & comparison

- **`src/git.rs`** — runs `git` subprocesses (`run_git`/`run_git_text`) and
  resolves comparison strategies: `upstream-ahead` (default), explicit `range`,
  and `only-uncommitted`. Also lists commits in a range (`get_commits_in_range`)
  and builds single-commit scopes (`parent..commit`, root commits diffed against
  the empty tree) for commit browsing.
- **`src/diff.rs`** — the heavy lifting. Discovers changed-file descriptors
  (`git diff --name-status`, rename-aware), then builds every `DiffFileView`:
  - `batch_line_highlights` parses add/delete line numbers from a single
    `git diff --unified=0` over all files.
  - blob reads are batched through one `git cat-file --batch` for every base/head
    object.
  - per file it builds the unified rows, the row-aligned side-by-side rows
    (`build_aligned_rows`), and word-level emphasis ranges (`compute_line_emphasis`,
    Myers char-diff via `similar`).
  - the whole set is built with `rayon` `par_iter`.

### Diff model

- **`src/model.rs`** — shared types: `ResolvedComparison`, `DiffFileDescriptor`
  (with `identity_path()` for rename-stable keying), `DiffFileView` (holds
  `unified_rows`, `aligned_rows`, per-side line emphasis), `UnifiedRow`/
  `UnifiedRowKind` (Context/Deleted/Added/Changed), `ViewMode`, `PaneSide`.
  `rows_for_mode()` selects aligned vs unified rows.

### Presentation helpers

- **`src/fold.rs`** — collapses long unchanged runs into `Fold` markers
  (3 context lines kept), mapping between raw lines and display rows
  (`build_display_rows`, `display_row_for_line`, `raw_line_at`).
- **`src/tree.rs`** — builds the file-tree sidebar rows grouped by directory
  (`build_tree_rows_collapsed`), plus fuzzy go-to-file matching (`fuzzy_matches`,
  `filtered_file_indexes`) and selection-scroll math.
- **`src/text.rs`** — pure unicode display-width helpers: `display_width`,
  `slice_columns`, and the char↔column range conversions
  (`char_range_to_column_range`, `column_range_to_char_range`) that keep CJK/
  emoji from shearing the panes.

### Syntax highlighting

- **`src/syntax.rs`** — loads the syntect `SyntaxSet` once (bundled grammars +
  any user `*.sublime-syntax` under `assets/syntaxes` / `.scry/syntaxes`).
- **`src/highlight.rs`** — `HighlightCache`: lazily highlights each file/side,
  caches styled char-ranges, and threads parse state line-to-line so multi-line
  constructs (block comments, template strings) highlight correctly. Invalidated
  on refresh and comparison-scope changes.

### Rendering & input

- **`src/render/mod.rs`** — frame drawing. `render_frame` takes `&AppState`, the
  file views, and a `RenderCtx` (the inputs that don't live in `AppState`:
  comparison, keybindings, highlight cache, noted lines, terminal size,
  watch/scope flags), and is split into `render_header` / `render_body_rows` /
  `render_footer`. Resolves syntax spans through the highlight cache over the
  visible column window, drawing the header (hunk counter, scope/changed flags),
  body (side-by-side or unified), tree sidebar, log panel, help and commit
  overlays, the styled footer legend, and the 1-column scrollbar thumb
  (`scrollbar_thumb_range`, shared with the app's drag hit-test).
- **`src/render/theme.rs`** — the semantic `UiTheme` (chrome, accent,
  selected_bg, status, search, gutter, diff colors) with dark/light/colorblind
  variants resolved once via `LazyLock`, a `NO_COLOR`/256-color `ColorMode`
  fallback, and `[theme]` config overrides merged in from `config.rs`.
- **`src/render/layout.rs`** — `FrameLayout` geometry and the clamped
  `TreeWidth`/`SplitPercent` newtypes, extracted to break the app↔render cycle
  (re-exported from `render` so existing paths resolve unchanged).
- **`src/app.rs`** — all terminal state (`AppState`) and the keypress state
  machine. State is grouped into `ViewPrefs` (view mode, tree/split sizing,
  fold/log toggles), `ReviewState`, `SearchState`, `Caches` (the `Rc`-shared
  display-row memo), an `InputMode` enum (Normal / Search / Goto / Note, each
  owning its edit buffer), and a `Modal` enum (None / Help / Commits) — the
  "two prompts at once" / "two modals at once" states are unrepresentable.
  `handle_keypress` dispatches to `handle_input_mode` (text prompts) and
  `dispatch_action` (the action table), returning an `Effect` for the event
  loop to carry out rather than mutating shared side-channel flags.
- **`src/terminal.rs`** — TUI lifecycle and the `ReviewSession` event loop,
  which owns the file views, the current/original comparisons, the review/note
  stores, the highlight cache, and the `AppState`. `run` polls crossterm events,
  drives the filesystem watcher (exponential-backoff debounce), and dispatches
  each `Effect` through `apply_effect` so `run` itself is pure scheduling.
  Diff rebuilds (refresh, commit-pick, scope-back) run on a worker thread over an
  mpsc channel mirroring the watcher; the UI stays interactive with a spinner
  while pending, stale input is drained on swap, and a monotonic sequence drops
  superseded results. Copies go to the clipboard (native tool + OSC 52 fallback).
  The watcher is worktree-aware: it resolves a `GitDirs` (per-worktree `--git-dir`
  plus shared `--git-common-dir`) and watches the working tree *and* any git dir
  outside it, so ref moves are caught even when `.git` is a gitlink file pointing
  into the main repo. `classify_change` treats paths under either git dir as
  internal; the `index.lock` lock gate probes the per-worktree dir.

### Persistence

- **`src/config.rs`** — loads `config.toml` via `toml` + `serde` with
  `deny_unknown_fields` (misspelled sections/keys error): the `[ui]` section
  (persistent defaults overridden by CLI flags), `[keybindings]` (per-action
  overrides, multi-key arrays, `"none"`/`[]` unbind), and `[theme]` color
  overrides. A single `const ACTIONS` table is the source of truth for every
  bindable action (name, default keys, help), enforced exhaustive against the
  `Action` enum, replacing the four previously hand-synced lists.
- **`src/session.rs`** — restores the current file + scroll position on reopen,
  keyed by comparison scope, in a small store under `.git/scry/` (graceful
  fallback when absent).
- **`src/diagnostics.rs`** — the panic hook (build-stamped crash report to the
  XDG state dir, restoring the terminal first) and `SCRY_LOG` file logging
  (never stderr).
- **`src/review.rs`** — `ReviewStore` under `.git/scry/reviewed/`. Reviewed marks
  are keyed by comparison scope + file content hash (path-stable across renames),
  so a file that changes after review is flagged rather than silently re-marked.
- **`src/note.rs`** — `NoteStore` under `.git/scry/notes/`. Per-line review notes,
  exportable as `path:line: text` for pasting into a PR, chat, or agent prompt.

## Comparison strategies

| Strategy | Resolves to | Trigger |
|----------|-------------|---------|
| `upstream-ahead` (default) | local branch vs its upstream | no flags |
| `range` | explicit `--base` / `--head` | `--strategy range` |
| `only-uncommitted` | working tree + untracked vs `HEAD` | `--only-uncommitted` |
| commit scope | `parent..commit` (or empty-tree for a root) | `b` overlay |

`--include-uncommitted` augments a strategy with working-tree/untracked files.

## Key patterns & invariants

- **One-directional data flow.** Nothing downstream of `model` mutates git
  state; `render` is a pure function of `(DiffFileView, AppState)`.
- **Batched git.** Startup and every refresh spend ~2 subprocess spawns total
  (`git diff --unified=0` + `git cat-file --batch`), not 2–3 per file. View
  construction is CPU-bound and parallelised with rayon.
- **Display-row vs raw-line coordinate spaces.** Folding introduces a separate
  display-row space; `fold.rs` is the single source of truth for the mapping,
  and search/hunk navigation always resolve through it.
- **Column vs char widths.** All horizontal math goes through `text.rs` so that
  wide glyphs occupy the right number of terminal columns; the highlight cache's
  char-range windows are converted to column ranges at render time.
- **Rename-stable keying.** Review marks and notes key on the head path
  (`identity_path()`), so a `old -> new` rename keeps its review state.
- **Cache invalidation.** The highlight cache is invalidated on any refresh and
  whenever the comparison scope changes (commit browsing), since the underlying
  blob content changes out from under the cached spans. The display-row memo
  (`Caches`, keyed by file/view/fold/generation) is `Rc`-shared so the keypress
  handler and the renderer reuse the same build instead of recomputing it.
- **Illegal states unrepresentable.** Mutually-exclusive UI state is modelled as
  enums (`InputMode`, `Modal`) and constrained newtypes (`LineNumber` for
  1-based lines vs 0-based row indices, `TreeWidth`/`SplitPercent` clamped on
  construction, `SearchMatches` only constructed non-empty), so the invariants
  hold by type rather than by call-site discipline.

## Extending scry

- **New comparison strategy** → add a resolver in `git.rs`, a variant in the
  CLI strategy enum (`cli.rs` / `model.rs`), and wire it in `resolve_comparison`.
- **New keybinding/action** → add an `Action` variant plus its row in the
  `ACTIONS` table (`config.rs`) — the exhaustive match makes a missing row a
  compile error — handle it in `app.rs::handle_keypress`, and document it in the
  help overlay (`render/mod.rs`) and README keymap.
- **New view affordance** → most rendering changes live in `render/mod.rs`;
  theme colors go in `render/theme.rs` and geometry in `render/layout.rs`; if
  they introduce a new coordinate mapping, put the mapping in `fold.rs`/`tree.rs`,
  never inline in the renderer.
- **New persisted state** → follow `review.rs`/`note.rs`: a small store under
  `.git/scry/`, keyed by comparison scope where it should not leak across ranges.

See [CONTRIBUTING.md](../CONTRIBUTING.md) for local setup, commit conventions, and the
release/versioning rules.

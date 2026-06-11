# scry

`scry` is a Rust TUI: interactive, side-by-side file review for git diffs with per-file navigation, vertical and horizontal scrolling, syntax highlighting, and added/deleted line tinting.

The name nods to *scrying* — gazing into a surface to perceive what's hidden — and echoes *scrutinize*: scry peers into a diff to surface exactly what changed.

## Quickstart

Choose one install method:

1. Install from this repository with Cargo:

```bash
cargo install --git https://github.com/kieran-bellew/scry
```

2. Run the installer script from this repository:

```bash
curl -fsSL https://raw.githubusercontent.com/kieran-bellew/scry/main/install.sh | bash
```

Installer script source: https://github.com/kieran-bellew/scry/blob/main/install.sh

The script checks for `cargo`, clones this project into a temporary directory, installs it, and removes the temporary checkout.
Bundled syntax grammars are compiled into the binary, so removing the checkout does not affect highlighting.

If you have local edits (including untracked files) and want to review them before committing, run:

```bash
scry --only-uncommitted
```

This opens the side-by-side review so you can check exactly what changed in your working tree.

### Watch mode

`--watch` keeps the review in sync with your working tree: scry watches the
repository for file changes and rebuilds the diff automatically (debounced, so
bursts of writes trigger a single refresh). Your current file, scroll position,
and search query are preserved across refreshes; reviewed marks behave as
usual (they are keyed by content hash, so a changed file drops its mark).

```bash
scry --only-uncommitted --watch
```

`R` triggers the same refresh manually in any mode.

### Unified view

`--unified` (or `-u`) starts in a single-column unified view: context lines
interleaved with deletions (`-`, base file) and additions (`+`, head file),
with both line-number columns shown. Press `s` at any time to toggle between
side-by-side and unified; search, hunk navigation, and horizontal scrolling
follow the active view.

### File tree sidebar

`--tree` (or press `e`) shows a sidebar listing every changed file grouped by
directory, with its git status, a check mark for reviewed files, and the
current file highlighted. The list auto-scrolls to keep the selection visible,
and clicking a file jumps straight to it. The sidebar auto-hides on terminals
narrower than 80 columns.

### Folding

Long unchanged runs collapse into dimmed `... N unchanged lines ...` markers,
keeping 3 context lines around every change — a 2000-line file with one hunk
shows just the hunk. Press `z` to expand/collapse everything (the view stays
anchored on the same content), or start with `--no-fold`. Search and hunk
navigation land on the right rows either way.

### Commit browsing

`b` opens an overlay listing every commit of the current comparison range,
newest first (`short-sha  subject  relative-time`). Move with `j`/`k` (or the
arrow keys) and press Enter to re-scope the diff to that single commit
(`parent..commit`; a root commit is diffed against git's empty tree). The
header shows the commit summary plus `[commit scope]` so you always know the
view is narrowed. Reviewed marks and notes are kept per scope, so reviewing a
branch commit-by-commit does not disturb the full-range review state. The
overlay's synthetic "working tree" / "full range" entry restores the original
comparison, and `backspace` / `-` steps back to the previously selected scope
(browser-back through your overlay picks). When the comparison range itself is
empty (e.g. `--only-uncommitted` with a clean tree), the COMMITS overlay falls
back to listing recent commits from `HEAD` so there is always something to
review. While scoped to a historical commit, watch-mode refreshes are
suspended (manual `R` still works); Esc or `b` closes the overlay without
changing anything.

## Features

- `upstream-ahead` strategy (default) to compare local branch changes against its upstream
- `range` strategy for explicit `--base` / `--head` comparison
- Optional `--include-uncommitted` mode to include working tree and untracked files
- `--only-uncommitted` mode to compare working tree and untracked files against `HEAD`
- `--watch` mode to auto-refresh the diff when files change (position and search are preserved)
- Manual refresh with `R` in any mode
- Unified view (`--unified` / `-u`, or toggle live with `s`) alongside the side-by-side default
- File tree sidebar (`--tree`, or toggle live with `e`) with git status, diff stats, reviewed marks, and click-to-select
- Unchanged regions fold into `... N unchanged lines ...` markers (toggle with `z`, disable with `--no-fold`)
- Word-level emphasis on the changed portion of modified lines
- Inline highlighting of search matches
- `o` opens the current file in your editor at the visible line (GUI editors: cursor/code/zed/subl get a line jump; set `SCRY_EDITOR` to override `$EDITOR`)
- `y` copies the current file path to the clipboard (OSC 52, works over SSH)
- `Y` copies the focused hunk's diff to the clipboard; `ctrl-y` copies the whole-file diff (valid unified-diff text)
- Tree directory headers collapse/expand on click (▸/▾ markers)
- `f` fuzzy go-to-file (`t` still works as an alias): type to filter the tree (fzf-style subsequence match), Enter jumps to the first hit, Esc cancels
- `b` commit browsing: pick any commit of the range to review it in isolation (`parent..commit`); when the range is empty the overlay lists recent commits from `HEAD` instead
- `backspace` / `-` step back to the previously selected commit scope (browser-back through `b`-overlay picks)
- `]` / `[` jump to the next/previous hunk (`}` / `{` kept as aliases)
- `Tab` / `Shift-Tab` cycle to the next/previous file, alongside `h`/`l` and the arrow keys
- `?` help overlay with the full keymap — it scrolls when taller than the viewport (`j`/`k`, PageUp/PageDown, with a `↑/↓ scroll` indicator); any other key dismisses it; the footer shows only the core keys
- `r` advances to the next unreviewed file, so a review pass is a single-key loop
- Fold markers show their hidden line range; click one (or press Enter) to expand just that fold
- Header shows a ◉ brandmark, dimmed directory + bold filename, status glyph, reviewed dot (●/◆/○), file counter, and ▸hunk counter; a second line carries the comparison summary, green/red +/- totals, review progress, and a teal `◉ watching` tag in watch mode. Reviewed files dim out in the tree
- With no changed files, the empty state shows a banner with the scry version plus a navigable recent-commit picker: `j`/`k` to move, Enter to review a commit, `backspace`/`-` to go back
- The footer status line shows `scry vX.Y.Z` right-aligned
- A reviewed file that changes afterwards is flagged: amber `Δ` in the tree, `[changed since review]` in the header
- Panels are resizable: drag either divider, or `<`/`>` for the tree and `alt-left`/`alt-right` for the pane split
- `L` toggles a small event log (refreshes, refresh failures, review marks, open/copy results)
- Side-by-side panes are row-aligned: a deletion sits opposite its replacement and insertions leave a blank row on the other side, so the panes never drift
- Review notes: `c` records a note at the visible line (amber gutter bar marks noted lines), `ctrl-n` copies all notes as `path:line: text`, and `scry --export-notes` prints them to stdout — paste into a PR, chat, or an agent prompt
- Side-by-side panes with independent horizontal scroll offsets
- A 1-column scrollbar thumb on the body, file tree, and help overlay; drag the body thumb to scroll
- Diff rebuilds (refresh, commit-pick, scope-back) run on a worker thread with a footer spinner, so the UI stays scrollable instead of freezing; refresh failures surface to the footer and the watch debounce backs off exponentially
- Session memory: reopening the same comparison restores the current file and scroll position (stored under `.git/scry/`)
- Mouse wheel and clicks respect open overlays — the wheel scrolls the overlay and body events are swallowed underneath it
- `scry -- <pathspec>` limits the review (and the comparison cache) to matching paths
- Keyboard and mouse navigation (including wheel + shift-wheel)
- Vim-like motion navigation (`h`/`j`/`k`/`l`, `g`/`G`, `Ctrl+u`/`Ctrl+d`)
- Configurable key bindings
- In-diff search (`/` + Enter, then `n` / `N` to navigate matches); `Esc` in normal mode clears an applied search
- Per-file reviewed toggles (`r`) with local persistence under `.git`
- Language-aware syntax highlighting and line-level add/delete tinting

## Examples

Side-by-side review with the file tree and folded unchanged regions:

![Side-by-side review with file tree and folds](docs/example_01.png)

Unified review with the file tree and folded unchanged regions:

![Unified review with file tree and folds](docs/example_03.png)

Full-width unified view with the scrollbar thumb and folded context:

![Full-width unified view with scrollbar](docs/example_04.png)

Commit browser with the event log open:

![Commit browser with the event log](docs/example_02.png)

## Usage

```bash
scry
scry --strategy upstream-ahead
scry --strategy range --base origin/main --head HEAD
scry --strategy range --base origin/main --include-uncommitted
scry --only-uncommitted
scry --only-uncommitted --watch
scry --unified
scry --tree
scry --theme dark
scry --config ~/.config/scry/config.toml
scry -- src/ docs/            # limit the review to matching pathspecs
```

Show help:

```bash
scry --help
```

Shell completions and a man page are generated from the CLI definition:

```bash
scry generate-completions zsh > _scry      # bash | zsh | fish | powershell | elvish
scry generate-man > scry.1
```

## Local Build and Usage Flow

Prerequisites:

- Rust toolchain (`cargo`)
- `git`
- Interactive terminal (TTY)

1. Build locally:

   ```bash
   cargo build --release --locked
   ./target/release/scry --help
   ```

2. Optionally install it to your local Cargo bin path:

   ```bash
   cargo install --path .
   scry --help
   ```

3. Run it inside any git repository you want to review:

   ```bash
   cd /path/to/your/repo

   # default: compare local branch commits vs upstream
   scry

   # explicit range
   scry --base origin/main --head HEAD

    # include uncommitted + untracked files
    scry --base origin/main --include-uncommitted

    # compare only working tree + untracked files against HEAD
    scry --only-uncommitted
    ```

If your branch has no upstream configured, use the explicit `--base` flow.

Theme selection:

- By default, `scry` prefers a dark syntax theme (better for black/dark terminals).
- Use `--theme auto|dark|light` to control rendering for your terminal.
- `--theme` takes precedence over `SCRY_THEME=dark|light`.
- `SCRY_COLORBLIND=1` swaps the red/green diff palette for a blue/orange one.
- `NO_COLOR` (any value) disables styling. `SCRY_COLOR=256|truecolor|none` overrides
  color-depth detection; otherwise truecolor is used when `COLORTERM` advertises it
  and quantized to the 256-color palette when it doesn't.
- Colors can be overridden per-field via a `[theme]` config section (below).

Key binding config:

- Default filesystem locations: `~/.config/scry/config.toml` or `$XDG_CONFIG_HOME/scry/config.toml`
- `--config <path>` to load specific config file
- `--no-config` to ignore config files
- Supported actions: `quit`, `previous_file`, `next_file`, `scroll_up`, `scroll_down`, `page_up`, `page_down`, `top`, `bottom`, `search`, `next_match`, `previous_match`, `next_hunk`, `previous_hunk`, `toggle_reviewed`, `refresh`, `toggle_view`, `toggle_tree`, `toggle_folds`, `open_editor`, `copy_path`, `goto_file`, `help`, `expand_fold`, `tree_narrower`, `tree_wider`, `split_left`, `split_right`, `toggle_log`, `add_note`, `export_notes`, `browse_commits`, `scope_back`, `clear_search` (no default key — `Esc` clears search in normal mode regardless)
- Key names: printable characters (`"j"`, including a literal `"-"`), arrows (`"left"`), `"tab"` / `"backtab"`, paging keys (`"pageup"`), modifiers (`"ctrl-u"`, `"alt-j"`)
- Entries under `[keybindings]` replace that action's defaults; omitted actions keep default bindings
- An action can bind multiple keys via an array (`next_file = ["l", "right", "tab"]`); `"none"` or `[]` unbinds it
- The config is parsed strictly: a misspelled section, key, or theme color is a hard error rather than being silently ignored

```toml
[ui]
# Persistent defaults; CLI flags override.
view = "unified"       # or "side-by-side" (default)
tree = true            # start with the file tree visible
tree_width = 32
split_percent = 50
fold = true            # fold unchanged regions
watch = false          # auto-refresh on file changes

[keybindings]
page_down = "J"
page_up = ["K", "pageup"]   # a string or an array of keys; "none"/[] unbinds
toggle_log = "none"         # disable the default binding

[theme]
# Per-field color overrides on top of the resolved dark/light theme.
# Values are "#rrggbb" / "#rgb" hex or a named ANSI color (red, bright-blue, …).
# Any omitted field falls through to the default; a misspelled key errors.
accent          = "#4ec9b0"
selected_bg     = "#2d4f4a"
status_added    = "green"
search_match_bg = "#5a4a00"
diff_add_bg     = "#16301c"
diff_del_bg     = "#3a1d1d"
```

Theme override keys (all optional): `accent`, `chrome`, `selected_bg`, `reviewed`,
`gutter`, `status_added`, `status_deleted`, `status_renamed`, `status_modified`,
`search_match_bg`, `search_match_fg`, `diff_del_bg`, `diff_add_bg`,
`diff_del_bg_focused`, `diff_add_bg_focused`, `diff_del_emphasis`, `diff_add_emphasis`.

Custom syntax grammars:

- `scry` loads syntect defaults, bundled scry grammars, plus any extra `.sublime-syntax` files found in:
  - `assets/syntaxes` (current working directory)
  - `.scry/syntaxes` (current working directory)
- Any `*.sublime-syntax` file added under this repo's `assets/syntaxes` is auto-bundled at build time.

Search and reviewed workflow:

- Press `/` to enter a search query for the current file (searches both panes).
- Press `Enter` to apply the query, then use `n` / `N` to jump matches.
- Press `r` to mark the current file reviewed/unreviewed.
- Reviewed state is persisted locally in `.git/scry/reviewed/` and keyed by comparison scope + file content hash.

Diagnostics:

- On a panic, `scry` restores the terminal and writes a crash report (build version, location, message, backtrace) to `$XDG_STATE_HOME/scry/` (falling back to `~/.local/state/scry/`).
- Set `SCRY_LOG` to enable file logging to the same state dir (e.g. `SCRY_LOG=debug` or `SCRY_LOG=debug=/path/to/log`). Logs go to a file, never stderr, so they can't corrupt the TUI.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for local setup, commit message conventions, and release/versioning rules.

## Architecture and Extension Guide

For a module-level map and extension plan, see [docs/architecture.md](docs/architecture.md).

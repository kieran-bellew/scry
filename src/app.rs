//! Terminal application state and the keypress → action state machine.
//!
//! [`AppState`] holds everything the event loop needs between frames, grouped
//! into [`ViewPrefs`], [`ReviewState`], [`SearchState`], [`Caches`], an
//! [`InputMode`] enum (the search/goto/note prompts) and a [`Modal`] enum (help
//! / commit overlay). `handle_keypress` resolves keys through the configured
//! bindings and dispatches to `handle_input_mode` / `dispatch_action`,
//! returning an [`Effect`] for the event loop to carry out.

use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::rc::Rc;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use regex::{Regex, RegexBuilder};

use crate::{
    config::{Action, KeyBindings},
    coords::{DisplayRow, RawLine},
    fold::{build_display_rows, build_hunk_start_lines, display_row_for_line, raw_line_at},
    git::CommitEntry,
    model::{
        DiffFileView, LineNumber, PaneOffsets, PaneSide, UnifiedRow, UnifiedRowKind, ViewMode,
    },
    render::{
        SplitPercent, TreeWidth, create_layout_for_mode, get_body_line_count,
        get_max_pane_offsets_for_mode, get_pane_for_column_in_mode, get_visible_line_count,
    },
    tree::{
        TreeRow, build_tree_rows_collapsed, filtered_file_indexes, tree_row_for_file,
        tree_scroll_for_selection,
    },
};

const MOUSE_WHEEL_SCROLL_LINES: usize = 3;
/// Context lines kept above the first change when focusing it on file switch.
const FILE_SWITCH_CONTEXT_LINES: usize = 3;
/// Rows of breathing room kept between an autoscroll target and the viewport
/// edge, so a focused hunk / match / line is not rendered flush against the
/// top or bottom of the body.
const AUTOSCROLL_MARGIN_ROWS: usize = 3;
/// Rows the event-log panel occupies (1 separator + entries).
pub(crate) const LOG_PANEL_ROWS: usize = 5;
const LOG_CAPACITY: usize = 200;
const MOUSE_WHEEL_HORIZONTAL_COLUMNS: usize = 8;

/// What a mouse drag is currently manipulating: a resizable divider, or the
/// body scrollbar thumb. `ScrollbarThumb` is the seam Lane C's scrollbar (C5)
/// uses — `handle_mouse` sets this target on a mousedown over the thumb, and
/// the drag arm here maps the pointer's body row to a scroll offset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DragTarget {
    TreeDivider,
    PaneDivider,
    /// Dragging the vertical scrollbar thumb in the body region. Constructed by
    /// [`AppState::begin_scrollbar_drag`], called from `handle_mouse` when a
    /// left mousedown lands on the body scrollbar thumb.
    ScrollbarThumb,
}

/// One selectable row of the commit-browsing overlay.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum CommitListItem {
    /// Restores the original full comparison; `label` is the display text.
    Original {
        label: String,
    },
    Commit(CommitEntry),
}

/// Selection state of the code-outline overlay: the extracted symbols for the
/// current file plus the highlighted index. Built (via tree-sitter) when the
/// overlay opens and discarded when it closes, so it always reflects the file
/// on screen.
#[derive(Clone, Debug)]
pub(crate) struct OutlineOverlayState {
    pub(crate) items: Vec<crate::syntree::OutlineItem>,
    pub(crate) selected: usize,
    /// Whether the current file's language is supported (vs an unsupported file
    /// type) — drives which empty-state hint the overlay shows.
    pub(crate) supported: bool,
}

/// Selection state of the commit-browsing overlay.
#[derive(Clone, Debug)]
pub(crate) struct CommitOverlayState {
    pub(crate) items: Vec<CommitListItem>,
    pub(crate) selected: usize,
    /// Index of the range anchor, if the user has marked one (Space). When set,
    /// Enter scopes the diff to the span between this anchor and `selected`
    /// (inclusive, order-independent). `None` ⇒ Enter picks the single
    /// highlighted commit.
    pub(crate) anchor: Option<usize>,
}

/// The single side effect a keypress asks the event loop to perform. A
/// keypress yields exactly one of these (most mutate `AppState` in place and
/// return `None`), so the loop matches one value instead of probing nine
/// fields of a side-channel struct. Side effects (clipboard, editor, store
/// writes) stay in the loop, not in `AppState`.
#[derive(Clone, Debug, Default)]
pub(crate) enum Effect {
    #[default]
    None,
    Quit,
    Refresh,
    /// (path, line) to open in the user's editor.
    OpenEditor(String, LineNumber),
    /// Path to copy to the system clipboard.
    CopyPath(String),
    /// (label, unified-diff text) to copy to the system clipboard. The label
    /// ("hunk" / "file diff") feeds the confirmation notice.
    CopyDiff(&'static str, String),
    /// (path, head line, text) of a note to record.
    AddNote(String, LineNumber, String),
    /// Export all notes to the clipboard.
    ExportNotes,
    /// Open the commit-browsing overlay (the caller fetches the commit list).
    BrowseCommits,
    /// Commit (or original-comparison entry) picked in the overlay.
    PickCommit(CommitListItem),
    /// A span of commits picked in the overlay (range anchor + endpoint). Both
    /// are `CommitListItem::Commit`; the loop resolves `older^..newer` (order
    /// handled in git). Carries (anchor, endpoint) as marked/highlighted.
    PickCommitRange(CommitListItem, CommitListItem),
    /// Return to the previously selected comparison scope.
    ScopeBack,
    /// (file index, now-reviewed) — the loop persists the review store.
    ReviewToggled(usize, bool),
}

/// The text-capture mode the UI is in. Exactly one input prompt can be active
/// at a time, so the three former `*_input_mode` bool + `*_input` String pairs
/// collapse into one enum that makes the illegal "two prompts at once" state
/// unrepresentable. Each variant owns its live edit buffer.
#[derive(Clone, Debug, Default)]
pub(crate) enum InputMode {
    #[default]
    Normal,
    Search(String),
    /// Go-to-file fuzzy finder. `buffer` is the live filter; `selected` is the
    /// highlighted index into the filtered match set
    /// (`filtered_file_indexes(files, buffer)`), navigable with the arrow keys.
    Goto {
        buffer: String,
        selected: usize,
    },
    Note(String),
}

/// A compiled query: the single matcher shared by line-index scanning (here),
/// the cross-file footer summary, and inline highlighting (render layer). Built
/// once per applied query from the raw pattern plus the regex/case toggles —
/// literal mode escapes the pattern, regex mode uses it raw, and
/// case-insensitivity flows through [`RegexBuilder`]. Holding one `Regex` keeps
/// "what counts as a match" identical everywhere it is consulted.
#[derive(Clone, Debug)]
pub(crate) struct SearchMatcher {
    regex: Regex,
}

impl SearchMatcher {
    /// Compile `pattern` honouring the mode flags. Returns the regex's own
    /// error string on failure so the caller can surface it in the prompt.
    pub(crate) fn compile(
        pattern: &str,
        regex_mode: bool,
        case_insensitive: bool,
    ) -> Result<Self, String> {
        let source = if regex_mode {
            pattern.to_string()
        } else {
            regex::escape(pattern)
        };
        RegexBuilder::new(&source)
            .case_insensitive(case_insensitive)
            .build()
            .map(|regex| Self { regex })
            .map_err(|err| err.to_string())
    }

    /// The compiled regex, for the render layer's inline highlighting.
    pub(crate) fn regex(&self) -> &Regex {
        &self.regex
    }

    /// Whether `text` contains at least one match (line-level predicate).
    fn is_match(&self, text: &str) -> bool {
        self.regex.is_match(text)
    }
}

/// A non-empty set of match line indexes for the current file plus the cursor
/// into them. Constructed only when there is at least one match, so its mere
/// presence (as `Some`) means "this file has matches" and `current` is always
/// a valid index — the empty/invalid combinations are unrepresentable.
#[derive(Clone, Debug)]
pub(crate) struct SearchMatches {
    line_indexes: Vec<RawLine>,
    current: usize,
}

impl SearchMatches {
    /// `None` when there are no matches; otherwise `current` is clamped in range.
    fn new(line_indexes: Vec<RawLine>, current: usize) -> Option<Self> {
        if line_indexes.is_empty() {
            return None;
        }
        let current = current.min(line_indexes.len() - 1);
        Some(Self {
            line_indexes,
            current,
        })
    }

    fn len(&self) -> usize {
        self.line_indexes.len()
    }

    fn current_line(&self) -> RawLine {
        self.line_indexes[self.current]
    }

    /// Whether stepping `forward` would leave this file's match set.
    fn at_boundary(&self, forward: bool) -> bool {
        if forward {
            self.current + 1 >= self.line_indexes.len()
        } else {
            self.current == 0
        }
    }

    /// Move the cursor one match in `forward`, wrapping within the file.
    fn step(&mut self, forward: bool) {
        if let Some(next) = next_match_index(self.line_indexes.len(), Some(self.current), forward) {
            self.current = next;
        }
    }

    fn set_current(&mut self, index: usize) {
        self.current = index.min(self.line_indexes.len() - 1);
    }
}

/// Search results that persist after the search prompt closes, so match
/// highlighting and n/N navigation keep working in Normal mode.
///
/// `regex_mode` and `case_sensitive` are toggles set in the search prompt
/// (defaults: literal pattern, case-*in*sensitive — the simplest "just find
/// it" behaviour). `matcher` is the compiled query; it and `matches` survive
/// in lockstep. `error` holds a failed-compile message: on an invalid regex we
/// keep the *prior* `matcher`/`matches` untouched (so the view does not blank)
/// and only surface the error — the next valid query clears it.
#[derive(Clone, Debug, Default)]
pub(crate) struct SearchState {
    pub(crate) query: String,
    matcher: Option<SearchMatcher>,
    matches: Option<SearchMatches>,
    regex_mode: bool,
    case_sensitive: bool,
    error: Option<String>,
}

/// Persistent view preferences: the knobs seeded from CLI/config at startup
/// and carried across watch-mode rebuilds. Grouping them collapses five
/// `initial_*` constructor params into one and shrinks the `AppState` surface.
#[derive(Clone, Debug)]
pub(crate) struct ViewPrefs {
    pub(crate) view_mode: ViewMode,
    pub(crate) show_file_tree: bool,
    pub(crate) fold_unchanged: bool,
    pub(crate) tree_width: TreeWidth,
    pub(crate) split_percent: SplitPercent,
    pub(crate) show_log: bool,
}

impl Default for ViewPrefs {
    fn default() -> Self {
        Self {
            view_mode: ViewMode::default(),
            show_file_tree: false,
            fold_unchanged: true,
            tree_width: TreeWidth::default(),
            split_percent: SplitPercent::default(),
            show_log: false,
        }
    }
}

/// Per-file review status and the running reviewed tally.
#[derive(Clone, Debug, Default)]
pub(crate) struct ReviewState {
    reviewed_by_file: Vec<bool>,
    changed_since_review_by_file: Vec<bool>,
    reviewed_count: usize,
}

/// Memoised derived data. `folds_generation` bumps whenever fold expansion
/// changes and is part of the display-row cache key.
#[derive(Clone, Debug, Default)]
pub(crate) struct Caches {
    folds_generation: u64,
    #[allow(clippy::type_complexity)]
    display_rows_cache:
        RefCell<Option<((usize, ViewMode, bool, u64), Rc<Vec<crate::fold::BodyRow>>)>>,
}

/// The full-screen modal currently captured, if any. Help and the commit
/// browser are mutually exclusive, so one enum replaces two flags.
#[derive(Clone, Debug, Default)]
pub(crate) enum Modal {
    #[default]
    None,
    /// Help overlay; payload is the vertical scroll offset (it can exceed the
    /// viewport on a short terminal).
    Help(usize),
    Commits(CommitOverlayState),
    /// Code-outline overlay: a navigable symbol list for the current file.
    Outline(OutlineOverlayState),
}

#[derive(Clone, Debug)]
pub(crate) struct AppState {
    pub(crate) file_index: usize,
    pub(crate) scroll_offset: DisplayRow,
    pane_offsets_by_file: Vec<PaneOffsets>,
    hunk_anchor_by_file: Vec<Option<RawLine>>,
    review: ReviewState,
    input_mode: InputMode,
    search: SearchState,
    pub(crate) focused_hunk_lines: Option<HashSet<RawLine>>,
    pub(crate) prefs: ViewPrefs,
    drag_target: Option<DragTarget>,
    expanded_folds_by_file: Vec<HashSet<usize>>,
    pub(crate) collapsed_dirs: HashSet<String>,
    /// Independent vertical scroll offset of the file tree (wheel-driven), so
    /// scrolling the tree does not move the selected file. Kept in sync to keep
    /// the selection visible when it changes via the keyboard.
    tree_scroll: usize,
    /// Last-rendered tree viewport height, cached from the terminal size on each
    /// input event so selection-reveal can run where the height isn't available.
    tree_viewport: usize,
    /// One-shot status message (action feedback); cleared on the next key.
    pub(crate) notice: Option<String>,
    /// Active full-screen modal (help / commit browser); captures all input.
    modal: Modal,
    log_entries: VecDeque<String>,
    session_start: Instant,
    caches: Caches,
}

impl AppState {
    pub(crate) fn new(file_count: usize, reviewed_by_file: Vec<bool>, view_mode: ViewMode) -> Self {
        let reviewed_by_file = if reviewed_by_file.len() == file_count {
            reviewed_by_file
        } else {
            vec![false; file_count]
        };
        let reviewed_count = reviewed_by_file
            .iter()
            .filter(|reviewed| **reviewed)
            .count();

        Self {
            file_index: 0,
            scroll_offset: DisplayRow::new(0),
            pane_offsets_by_file: vec![PaneOffsets::default(); file_count],
            hunk_anchor_by_file: vec![None; file_count],
            review: ReviewState {
                reviewed_by_file,
                changed_since_review_by_file: vec![false; file_count],
                reviewed_count,
            },
            input_mode: InputMode::Normal,
            search: SearchState::default(),
            focused_hunk_lines: None,
            prefs: ViewPrefs {
                view_mode,
                ..ViewPrefs::default()
            },
            drag_target: None,
            expanded_folds_by_file: vec![HashSet::new(); file_count],
            collapsed_dirs: HashSet::new(),
            tree_scroll: 0,
            tree_viewport: 0,
            notice: None,
            modal: Modal::None,
            log_entries: VecDeque::new(),
            session_start: Instant::now(),
            caches: Caches::default(),
        }
    }

    /// Rebuild state for a fresh set of file views (watch mode / manual
    /// refresh), preserving the previous position where possible: the current
    /// file is matched by path, scroll is carried over (clamped on next draw),
    /// and the active search query is re-applied against the new content.
    pub(crate) fn rebuilt(
        previous: &AppState,
        files: &[DiffFileView],
        reviewed_by_file: Vec<bool>,
        previous_path: Option<&str>,
    ) -> Self {
        let mut state = Self::new(files.len(), reviewed_by_file, previous.prefs.view_mode);
        state.prefs = previous.prefs.clone();
        state.collapsed_dirs = previous.collapsed_dirs.clone();
        state.log_entries = previous.log_entries.clone();
        state.session_start = previous.session_start;
        if files.is_empty() {
            return state;
        }

        if let Some(path) = previous_path
            && let Some(index) = files
                .iter()
                .position(|file| file.descriptor.display_path == path)
        {
            state.file_index = index;
            state.scroll_offset = previous.scroll_offset;
        } else {
            state.scroll_to_first_change(files);
        }

        state.search.query = previous.search.query.clone();
        state.refresh_search_matches_for_current_file(files);
        state
    }

    pub(crate) fn current_offsets(&self) -> PaneOffsets {
        self.pane_offsets_by_file[self.file_index]
    }

    pub(crate) fn set_current_offsets(&mut self, pane_offsets: PaneOffsets) {
        self.pane_offsets_by_file[self.file_index] = pane_offsets;
    }

    pub(crate) fn reviewed_count(&self) -> usize {
        self.review.reviewed_count
    }

    pub(crate) fn is_current_file_reviewed(&self) -> bool {
        self.review.reviewed_by_file[self.file_index]
    }

    pub(crate) fn toggle_current_file_reviewed(&mut self) -> bool {
        let reviewed = &mut self.review.reviewed_by_file[self.file_index];
        if *reviewed {
            *reviewed = false;
            self.review.reviewed_count = self.review.reviewed_count.saturating_sub(1);
        } else {
            *reviewed = true;
            self.review.reviewed_count = self.review.reviewed_count.saturating_add(1);
        }

        *reviewed
    }

    /// Switch between side-by-side and unified views. Row indexes differ
    /// between modes, so hunk focus and search matches are recomputed, and the
    /// scroll position is re-anchored to the same content (same recipe as
    /// `toggle_folds`) so the toggle doesn't jump the viewport.
    pub(crate) fn toggle_view_mode(&mut self, files: &[DiffFileView]) {
        if files.is_empty() {
            self.prefs.view_mode = match self.prefs.view_mode {
                ViewMode::SideBySide => ViewMode::Unified,
                ViewMode::Unified => ViewMode::SideBySide,
            };
            return;
        }
        let old_rows = self.current_display_rows(files);
        let anchor = raw_line_at(&old_rows, self.scroll_offset);
        self.prefs.view_mode = match self.prefs.view_mode {
            ViewMode::SideBySide => ViewMode::Unified,
            ViewMode::Unified => ViewMode::SideBySide,
        };
        self.focused_hunk_lines = None;
        for anchor in &mut self.hunk_anchor_by_file {
            *anchor = None;
        }
        self.refresh_search_matches_for_current_file(files);
        let new_rows = self.current_display_rows(files);
        self.scroll_offset = display_row_for_line(&new_rows, anchor);
    }

    /// Re-anchor the scroll position across a terminal resize so the user keeps
    /// looking at the *same content line*, not the same row index.
    ///
    /// The display-row list is geometry of the diff, independent of terminal
    /// size, so the raw line at the top of the viewport is stable across a
    /// resize. What changes is the viewport height (`get_body_line_count`) and
    /// therefore `max_scroll`: when the terminal grows, the old offset would be
    /// clamped up, pushing the anchored content down and out of the top row —
    /// permanently, since shrinking again does not restore it.
    ///
    /// We capture the top raw line *before* the resize, then re-derive the
    /// offset from it against the new viewport and clamp. The anchored line
    /// returns to (at/near) the top. `new_rows` is the terminal height *after*
    /// the resize. Returns whether the offset actually moved.
    pub(crate) fn anchor_scroll_across_resize(
        &mut self,
        files: &[DiffFileView],
        new_rows: u16,
    ) -> bool {
        if files.is_empty() {
            return false;
        }
        let display_rows = self.current_display_rows(files);
        let anchor = raw_line_at(&display_rows, self.scroll_offset);
        let target = display_row_for_line(&display_rows, anchor);
        let max_scroll = max_scroll_for_current_file(files, self, new_rows);
        let next_offset = target.min(max_scroll);
        let changed = next_offset != self.scroll_offset;
        self.scroll_offset = next_offset;

        // If a hunk is focused, the top-line anchor can still push it off the
        // bottom when the viewport shrinks. Pull it back into view with margin
        // so the highlighted hunk stays visible across the resize.
        let focus_changed = self
            .focused_hunk_lines
            .as_ref()
            .and_then(|lines| lines.iter().min().copied())
            .map(|first| self.autoscroll_to_line_with_margin(files, first, new_rows))
            .unwrap_or(false);

        changed || focus_changed
    }

    /// Scroll just enough to bring the display row showing `raw_line` into the
    /// viewport plus [`AUTOSCROLL_MARGIN_ROWS`] of margin, leaving the offset
    /// untouched when the line is already comfortably visible. Returns whether
    /// the offset moved. See [`autoscroll_offset_with_margin`].
    pub(crate) fn autoscroll_to_line_with_margin(
        &mut self,
        files: &[DiffFileView],
        raw_line: RawLine,
        rows: u16,
    ) -> bool {
        if files.is_empty() {
            return false;
        }
        let display_rows = self.current_display_rows(files);
        let target = display_row_for_line(&display_rows, raw_line);
        let (next, changed) = autoscroll_offset_with_margin(
            self.scroll_offset,
            target,
            visible_body_rows(self, rows),
            AUTOSCROLL_MARGIN_ROWS,
            max_scroll_for_current_file(files, self, rows),
        );
        self.scroll_offset = next;
        changed
    }

    pub(crate) fn reviewed_flags(&self) -> &[bool] {
        &self.review.reviewed_by_file
    }

    pub(crate) fn changed_since_review_flags(&self) -> &[bool] {
        &self.review.changed_since_review_by_file
    }

    pub(crate) fn set_changed_since_review(&mut self, flags: Vec<bool>) {
        if flags.len() == self.review.reviewed_by_file.len() {
            self.review.changed_since_review_by_file = flags;
        }
    }

    /// Append a session-timestamped entry to the event log (ring buffer).
    pub(crate) fn push_log(&mut self, message: impl Into<String>) {
        let elapsed = self.session_start.elapsed().as_secs();
        let entry = format!(
            "[{:02}:{:02}] {}",
            elapsed / 60,
            elapsed % 60,
            message.into()
        );
        self.log_entries.push_back(entry);
        while self.log_entries.len() > LOG_CAPACITY {
            self.log_entries.pop_front();
        }
    }

    pub(crate) fn log_entries(&self) -> &VecDeque<String> {
        &self.log_entries
    }

    /// Body rows consumed by the log panel when visible.
    pub(crate) fn log_rows(&self) -> usize {
        if self.prefs.show_log {
            LOG_PANEL_ROWS
        } else {
            0
        }
    }

    /// The compiled matcher for the applied query (`None` when no search is
    /// active), so the render layer highlights using the exact same regex that
    /// drives navigation and the cross-file footer summary.
    pub(crate) fn active_search_matcher(&self) -> Option<&SearchMatcher> {
        self.search.matcher.as_ref()
    }

    /// The line/row index of the current `n`/`N` match in the current file, so
    /// the render layer can give it a distinct (stronger) highlight than the
    /// other matches. Matches the `BodyRow::Line` index used in the body loop.
    pub(crate) fn current_search_match_line(&self) -> Option<RawLine> {
        self.search
            .matches
            .as_ref()
            .map(SearchMatches::current_line)
    }

    /// Clear an applied search: reset the query, drop the cached matches, and
    /// clear any search notice/indicator. Returns `true` if there was an active
    /// search to clear (so callers can treat the keypress as consumed).
    pub(crate) fn clear_search(&mut self) -> bool {
        if self.search.query.is_empty() && self.search.matches.is_none() {
            return false;
        }
        self.search = SearchState::default();
        self.notice = None;
        true
    }

    pub(crate) fn toggle_file_tree(&mut self) {
        self.prefs.show_file_tree = !self.prefs.show_file_tree;
    }

    pub(crate) fn open_commit_overlay(&mut self, items: Vec<CommitListItem>) {
        if items.is_empty() {
            return;
        }
        // Start on the first real commit, skipping the leading "working tree" /
        // restore row (which can't anchor a range) — so Space marks a range
        // immediately on open instead of no-opping on the un-anchorable row.
        let selected = items
            .iter()
            .position(|item| matches!(item, CommitListItem::Commit(_)))
            .unwrap_or(0);
        self.modal = Modal::Commits(CommitOverlayState {
            items,
            selected,
            anchor: None,
        });
    }

    /// Toggle the code-outline overlay for the current file. Opening extracts
    /// the symbols via tree-sitter from the head (right) text; a file with no
    /// supported language or no symbols opens an (empty) overlay that shows a
    /// "no symbols" message rather than silently no-opping, so the key always
    /// gives feedback. Pressing the key again (or from any other modal state)
    /// closes it.
    pub(crate) fn toggle_outline_overlay(&mut self, files: &[DiffFileView]) {
        if matches!(self.modal, Modal::Outline(_)) {
            self.modal = Modal::None;
            return;
        }
        if files.is_empty() {
            return;
        }
        let file = &files[self.file_index];
        let items = outline_items_for_file(file);
        let supported =
            file.descriptor.head_path.as_deref().is_some_and(|path| {
                crate::syntree::outline_supports_path(std::path::Path::new(path))
            });
        // Start the selection on the symbol at or just before the current
        // viewport line, so opening the outline lands near where you are.
        let selected = self.outline_selection_near_viewport(files, &items);
        self.modal = Modal::Outline(OutlineOverlayState {
            items,
            selected,
            supported,
        });
    }

    /// The index of the outline symbol at or just before the line currently at
    /// the top of the viewport (0 when the list is empty or the viewport is
    /// above the first symbol).
    fn outline_selection_near_viewport(
        &self,
        files: &[DiffFileView],
        items: &[crate::syntree::OutlineItem],
    ) -> usize {
        if items.is_empty() {
            return 0;
        }
        let display_rows = self.current_display_rows(files);
        let top_raw = raw_line_at(&display_rows, self.scroll_offset);
        let file = &files[self.file_index];
        let rows = file.rows_for_mode(self.prefs.view_mode);
        let top_head_line = rows
            .get(top_raw.get())
            .and_then(|row| row.right_index)
            .unwrap_or(0);
        // Last symbol whose line is <= the viewport's top head line.
        items
            .iter()
            .rposition(|item| item.line <= top_head_line)
            .unwrap_or(0)
    }

    /// Outline overlay items and selected index, for rendering.
    pub(crate) fn outline_overlay_view(
        &self,
    ) -> Option<(&[crate::syntree::OutlineItem], usize, bool)> {
        match &self.modal {
            Modal::Outline(overlay) => Some((
                overlay.items.as_slice(),
                overlay.selected,
                overlay.supported,
            )),
            _ => None,
        }
    }

    /// Move the outline-overlay selection by `delta`, clamped to the list.
    fn move_outline_selection(&mut self, delta: isize) {
        if let Modal::Outline(overlay) = &mut self.modal {
            let last = overlay.items.len().saturating_sub(1) as isize;
            overlay.selected = (overlay.selected as isize + delta).clamp(0, last) as usize;
        }
    }

    /// Jump the diff body to the head line of the currently selected outline
    /// symbol and close the overlay. A no-op (just closes) when the list is
    /// empty. Reuses the same fold-aware line→display-row mapping the rest of
    /// the navigation uses, so the jump respects folds and scroll clamping.
    fn jump_to_selected_outline_symbol(&mut self, files: &[DiffFileView], rows: u16) {
        let Modal::Outline(overlay) = &self.modal else {
            return;
        };
        let target_head_line = overlay.items.get(overlay.selected).map(|item| item.line);
        self.modal = Modal::None;
        let Some(head_line) = target_head_line else {
            return;
        };
        if files.is_empty() {
            return;
        }
        let raw_line =
            raw_line_for_head_line(&files[self.file_index], self.prefs.view_mode, head_line);
        let display_rows = self.current_display_rows(files);
        let max_scroll = max_scroll_for_current_file(files, self, rows);
        self.scroll_offset = display_row_for_line(&display_rows, raw_line)
            .saturating_sub(FILE_SWITCH_CONTEXT_LINES)
            .min(max_scroll);
    }

    /// Overlay items and selected index, for rendering.
    pub(crate) fn commit_overlay_view(&self) -> Option<(&[CommitListItem], usize)> {
        match &self.modal {
            Modal::Commits(overlay) => Some((overlay.items.as_slice(), overlay.selected)),
            _ => None,
        }
    }

    /// The marked range anchor index, if the commit overlay is open and the
    /// user has set one (Space). Rendered as a marked row distinct from the
    /// highlighted endpoint, with the rows between them tinted as the span.
    pub(crate) fn commit_overlay_anchor(&self) -> Option<usize> {
        match &self.modal {
            Modal::Commits(overlay) => overlay.anchor,
            _ => None,
        }
    }

    /// Whether the help overlay is currently captured.
    pub(crate) fn is_help_visible(&self) -> bool {
        matches!(self.modal, Modal::Help(_))
    }

    /// Vertical scroll offset of the help overlay (0 when help isn't open).
    pub(crate) fn help_scroll(&self) -> usize {
        match self.modal {
            Modal::Help(scroll) => scroll,
            _ => 0,
        }
    }

    /// Whether any full-screen modal/overlay is currently captured. Mouse
    /// handling routes wheel/click to the overlay and swallows body events
    /// while this is true.
    pub(crate) fn modal_is_open(&self) -> bool {
        !matches!(self.modal, Modal::None)
    }

    /// Scroll the help overlay by `delta` lines (clamped at the top). The lower
    /// bound is enforced at render time against the help content height, so the
    /// mouse path only needs to guard the top.
    fn scroll_help(&mut self, delta: isize) {
        if let Modal::Help(scroll) = &mut self.modal {
            *scroll = (*scroll as isize + delta).max(0) as usize;
        }
    }

    /// Move the commit-overlay selection by `delta`, clamped to the list.
    fn move_commit_selection(&mut self, delta: isize) {
        if let Modal::Commits(overlay) = &mut self.modal {
            let last = overlay.items.len().saturating_sub(1) as isize;
            overlay.selected = (overlay.selected as isize + delta).clamp(0, last) as usize;
        }
    }

    /// Begin dragging the body scrollbar thumb. Called from `handle_mouse` on a
    /// left mousedown that lands on the thumb. The drag arm in `handle_mouse`
    /// then maps pointer rows to scroll offsets until the button is released.
    pub(crate) fn begin_scrollbar_drag(&mut self) {
        self.drag_target = Some(DragTarget::ScrollbarThumb);
    }

    /// Close the active modal (mouse click outside a list item, etc.).
    fn close_modal(&mut self) {
        self.modal = Modal::None;
    }

    /// Resolve a click at full-screen terminal row `row` in the commit overlay
    /// to the item there, selecting it and returning a `PickCommit` effect. The
    /// overlay reserves three header rows; items below scroll the same way the
    /// renderer scrolls them (`tree_scroll_for_selection`). A click on a header
    /// or empty row is a no-op (`None`).
    fn pick_commit_at_row(&mut self, row: usize, body_line_count: usize) -> Option<Effect> {
        let Modal::Commits(overlay) = &mut self.modal else {
            return None;
        };
        const HEADER_ROWS: usize = 3;
        if row < HEADER_ROWS {
            return None;
        }
        let visible_rows = body_line_count.saturating_sub(HEADER_ROWS).max(1);
        let scroll = tree_scroll_for_selection(overlay.selected, overlay.items.len(), visible_rows);
        let clicked_index = scroll + (row - HEADER_ROWS);
        if clicked_index >= overlay.items.len() {
            return None;
        }
        overlay.selected = clicked_index;
        // A click with a live anchor completes the range, mirroring Enter.
        let effect = commit_overlay_pick(overlay);
        self.modal = Modal::None;
        Some(effect)
    }

    /// Clear hunk focus and the current file's hunk anchor — every scroll or
    /// file move leaves the highlighted hunk, so navigation re-derives it.
    fn clear_hunk_focus(&mut self) {
        self.focused_hunk_lines = None;
        self.hunk_anchor_by_file[self.file_index] = None;
    }

    /// Display rows for the current file, memoized — scroll math, hunk
    /// navigation, mouse handling, and the renderer can each request these
    /// several times per keypress, and a rebuild is O(file lines). Shared via
    /// `Rc` so a cache hit is a refcount bump, not a clone of the row vector.
    pub(crate) fn current_display_rows(
        &self,
        files: &[DiffFileView],
    ) -> Rc<Vec<crate::fold::BodyRow>> {
        let key = (
            self.file_index,
            self.prefs.view_mode,
            self.prefs.fold_unchanged,
            self.caches.folds_generation,
        );
        if let Some((cached_key, rows)) = self.caches.display_rows_cache.borrow().as_ref()
            && *cached_key == key
        {
            return Rc::clone(rows);
        }
        let rows = Rc::new(build_display_rows(
            &files[self.file_index],
            self.prefs.view_mode,
            self.prefs.fold_unchanged,
            &self.expanded_folds_by_file[self.file_index],
        ));
        *self.caches.display_rows_cache.borrow_mut() = Some((key, Rc::clone(&rows)));
        rows
    }

    /// Expand a single fold (by its first hidden raw line) in the current file.
    pub(crate) fn expand_fold(&mut self, first: usize) {
        self.expanded_folds_by_file[self.file_index].insert(first);
        self.caches.folds_generation += 1;
    }

    /// Expand the first fold visible in the viewport, keeping the view
    /// anchored where it was.
    pub(crate) fn expand_first_visible_fold(&mut self, files: &[DiffFileView], rows: u16) {
        if files.is_empty() {
            return;
        }
        let display_rows = self.current_display_rows(files);
        let body = get_body_line_count(rows as usize);
        let target = display_rows
            .iter()
            .skip(self.scroll_offset.get())
            .take(body)
            .find_map(|row| match row {
                crate::fold::BodyRow::Fold { first, .. } => Some(*first),
                crate::fold::BodyRow::Line(_) => None,
            });
        if let Some(first) = target {
            let anchor = raw_line_at(&display_rows, self.scroll_offset);
            self.expand_fold(first);
            let new_rows = self.current_display_rows(files);
            self.scroll_offset = display_row_for_line(&new_rows, anchor);
        }
    }

    /// 1-based head-file line number at the top of the viewport, for jumping
    /// into an editor. Deleted rows resolve to the nearest head line.
    pub(crate) fn current_editor_line(&self, files: &[DiffFileView]) -> LineNumber {
        if files.is_empty() {
            return LineNumber::from_one_based(1);
        }
        let display_rows = self.current_display_rows(files);
        let raw = raw_line_at(&display_rows, self.scroll_offset).get();
        let file = &files[self.file_index];
        let rows = file.rows_for_mode(self.prefs.view_mode);
        rows.get(raw)
            .and_then(|row| row.right_index)
            .or_else(|| {
                rows[raw.min(rows.len().saturating_sub(1))..]
                    .iter()
                    .find_map(|row| row.right_index)
            })
            .map(LineNumber::from_row_index)
            .unwrap_or(LineNumber::from_one_based(1))
    }

    /// Toggle folding of unchanged regions, re-anchoring the scroll position
    /// so the same content stays in view.
    pub(crate) fn toggle_folds(&mut self, files: &[DiffFileView]) {
        if files.is_empty() {
            self.prefs.fold_unchanged = !self.prefs.fold_unchanged;
            return;
        }
        let old_rows = self.current_display_rows(files);
        let anchor = raw_line_at(&old_rows, self.scroll_offset);
        self.prefs.fold_unchanged = !self.prefs.fold_unchanged;
        for expanded in &mut self.expanded_folds_by_file {
            expanded.clear();
        }
        self.caches.folds_generation += 1;
        let new_rows = self.current_display_rows(files);
        self.scroll_offset = display_row_for_line(&new_rows, anchor);
    }

    pub(crate) fn adjust_tree_width(&mut self, delta: isize) {
        self.prefs.tree_width = self.prefs.tree_width.adjusted(delta);
    }

    pub(crate) fn adjust_split_percent(&mut self, delta: isize) {
        self.prefs.split_percent = self.prefs.split_percent.adjusted(delta);
    }

    /// Scroll to the first change of the current file, keeping a few context
    /// lines above it. Files with no changes (or empty lists) stay at the top.
    pub(crate) fn scroll_to_first_change(&mut self, files: &[DiffFileView]) {
        if files.is_empty() {
            self.scroll_offset = DisplayRow::new(0);
            return;
        }
        let hunk_starts = build_hunk_start_lines(&files[self.file_index], self.prefs.view_mode);
        self.scroll_offset = match hunk_starts.first() {
            Some(start) => {
                let rows = self.current_display_rows(files);
                display_row_for_line(&rows, *start).saturating_sub(FILE_SWITCH_CONTEXT_LINES)
            }
            None => DisplayRow::new(0),
        };
    }

    /// Jump directly to a file (tree click); resets per-file position state
    /// the same way sequential file navigation does.
    pub(crate) fn select_file(&mut self, file_index: usize, files: &[DiffFileView]) {
        if file_index >= files.len() || file_index == self.file_index {
            return;
        }
        self.file_index = file_index;
        self.focused_hunk_lines = None;
        self.hunk_anchor_by_file[file_index] = None;
        self.pane_offsets_by_file[file_index] = PaneOffsets::default();
        self.scroll_to_first_change(files);
        self.refresh_search_matches_for_current_file(files);
        self.reveal_selected_in_tree(files);
    }

    /// Nudge `tree_scroll` the minimum needed to keep the selected file's row
    /// visible after a selection change (keyboard nav, click, go-to-file). Free
    /// wheel-scrolling is otherwise untouched, so scrolling the tree never moves
    /// the open file.
    pub(crate) fn reveal_selected_in_tree(&mut self, files: &[DiffFileView]) {
        let visible = self.tree_viewport.max(1);
        let tree_rows = build_tree_rows_collapsed(files, self.goto_filter(), &self.collapsed_dirs);
        if tree_rows.is_empty() {
            self.tree_scroll = 0;
            return;
        }
        let selected_row = tree_row_for_file(&tree_rows, self.file_index).unwrap_or(0);
        if selected_row < self.tree_scroll {
            self.tree_scroll = selected_row;
        } else if selected_row >= self.tree_scroll + visible {
            self.tree_scroll = selected_row + 1 - visible;
        }
        let max = tree_rows.len().saturating_sub(visible);
        self.tree_scroll = self.tree_scroll.min(max);
    }

    /// Scroll the file tree independently of the selection (mouse wheel). The
    /// selected file and its diff are untouched.
    fn scroll_tree(&mut self, delta: isize, files: &[DiffFileView]) {
        let visible = self.tree_viewport.max(1);
        let tree_rows = build_tree_rows_collapsed(files, self.goto_filter(), &self.collapsed_dirs);
        let max = tree_rows.len().saturating_sub(visible) as isize;
        self.tree_scroll = (self.tree_scroll as isize + delta).clamp(0, max) as usize;
    }

    /// Read-only access to the tree's vertical scroll offset (used by the renderer).
    pub(crate) fn tree_scroll(&self) -> usize {
        self.tree_scroll
    }

    /// The live go-to-file filter ("" when inactive) — filters the tree.
    pub(crate) fn goto_filter(&self) -> &str {
        match &self.input_mode {
            InputMode::Goto { buffer, .. } => buffer,
            _ => "",
        }
    }

    pub(crate) fn is_goto_input_mode(&self) -> bool {
        matches!(self.input_mode, InputMode::Goto { .. })
    }

    /// While in go-to-file mode, the file index of the currently highlighted
    /// match (the `selected`-th entry of the filtered list), or `None` when not
    /// in goto mode or the match set is empty. The renderer uses this to
    /// highlight the goto-selected file rather than the open `file_index`.
    pub(crate) fn goto_selected_file_index(&self, files: &[DiffFileView]) -> Option<usize> {
        match &self.input_mode {
            InputMode::Goto { buffer, selected } => {
                filtered_file_indexes(files, buffer).get(*selected).copied()
            }
            _ => None,
        }
    }

    pub(crate) fn search_status_text(&self) -> String {
        if let Some(notice) = &self.notice {
            return notice.clone();
        }
        match &self.input_mode {
            InputMode::Note(buffer) => return format!("note: {buffer}"),
            // `selected` is 0-based into the filtered match set; show it 1-based
            // as a match position. The total isn't available here (it needs
            // `files`), so the renderer-side highlight carries the rest.
            InputMode::Goto { buffer, selected } => {
                return format!("goto: {buffer} (#{})", selected + 1);
            }
            // Live prompt: show the mode flags and any standing compile error so
            // an invalid pattern is visible while it is being typed/fixed.
            InputMode::Search(buffer) => {
                let prompt = format!("search{}: /{buffer}", self.search_mode_suffix());
                return match &self.search.error {
                    Some(error) => format!("{prompt}  (invalid regex: {error})"),
                    None => prompt,
                };
            }
            InputMode::Normal => {}
        }

        if self.search.query.is_empty() {
            return String::new();
        }

        let suffix = self.search_mode_suffix();
        match &self.search.matches {
            None => format!("search{suffix}: /{} (no matches)", self.search.query),
            Some(matches) => format!(
                "search{suffix}: /{} ({}/{})",
                self.search.query,
                matches.current + 1,
                matches.len()
            ),
        }
    }

    /// Compact " [re]"/" [aA]" suffix advertising the active search toggles
    /// (regex mode and case-sensitivity), empty when both are at their default.
    fn search_mode_suffix(&self) -> String {
        let mut flags = Vec::new();
        if self.search.regex_mode {
            flags.push("re");
        }
        if self.search.case_sensitive {
            flags.push("aA");
        }
        if flags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", flags.join(" "))
        }
    }

    fn refresh_search_matches_for_current_file(&mut self, files: &[DiffFileView]) {
        if self.search.query.is_empty() {
            self.search.matcher = None;
            self.search.matches = None;
            self.search.error = None;
            return;
        }

        // (Re)compile from the current query + toggles. On failure keep the
        // prior matcher/matches so the view doesn't blank; just record the
        // error for the prompt. A successful compile clears any prior error.
        match SearchMatcher::compile(
            &self.search.query,
            self.search.regex_mode,
            !self.search.case_sensitive,
        ) {
            Ok(matcher) => {
                self.search.matcher = Some(matcher);
                self.search.error = None;
            }
            Err(error) => {
                self.search.error = Some(error);
                return;
            }
        }

        let matcher = self
            .search
            .matcher
            .as_ref()
            .expect("matcher set on successful compile");
        let current_file = &files[self.file_index];
        let indexes = build_search_match_line_indexes(current_file, matcher, self.prefs.view_mode);
        self.search.matches = SearchMatches::new(indexes, 0);
    }

    fn jump_to_search_match(&mut self, files: &[DiffFileView], rows: u16, forward: bool) {
        // Stepping past the last (or before the first) match hops to the next
        // file containing the query instead of wrapping within this file —
        // n/N walk the whole diff. Falls back to in-file wrap when no other
        // file matches.
        let at_boundary = match &self.search.matches {
            Some(matches) => matches.at_boundary(forward),
            None => true,
        };
        if at_boundary
            && !self.search.query.is_empty()
            && files.len() > 1
            && let Some((file_index, count)) = self.find_next_file_with_match(files, forward)
        {
            self.select_file(file_index, files);
            // select_file recomputed matches; position at the edge we enter from.
            let position = if forward { 0 } else { count.saturating_sub(1) };
            if let Some(matches) = self.search.matches.as_mut() {
                matches.set_current(position);
            }
            self.scroll_to_current_match(files, rows);
            return;
        }

        // In-file step (wraps within the file when there is no other match).
        if let Some(matches) = self.search.matches.as_mut() {
            matches.step(forward);
        }
        self.scroll_to_current_match(files, rows);
    }

    /// Scroll so the current search match is in view (no-op when none).
    fn scroll_to_current_match(&mut self, files: &[DiffFileView], rows: u16) {
        let Some(target_line) = self
            .search
            .matches
            .as_ref()
            .map(SearchMatches::current_line)
        else {
            return;
        };
        let display_rows = self.current_display_rows(files);
        let max_scroll = max_scroll_for_current_file(files, self, rows);
        self.scroll_offset = display_row_for_line(&display_rows, target_line).min(max_scroll);
    }

    /// Next file (cyclic, excluding the current one) containing the query;
    /// returns its index and match count.
    fn find_next_file_with_match(
        &self,
        files: &[DiffFileView],
        forward: bool,
    ) -> Option<(usize, usize)> {
        let matcher = self.search.matcher.as_ref()?;
        let file_count = files.len();
        (1..file_count)
            .map(|step| {
                if forward {
                    (self.file_index + step) % file_count
                } else {
                    (self.file_index + file_count - step) % file_count
                }
            })
            .find_map(|index| {
                let count =
                    build_search_match_line_indexes(&files[index], matcher, self.prefs.view_mode)
                        .len();
                (count > 0).then_some((index, count))
            })
    }

    fn jump_to_hunk(&mut self, files: &[DiffFileView], rows: u16, forward: bool) {
        let display_rows = self.current_display_rows(files);
        let current_anchor = self
            .focused_hunk_lines
            .as_ref()
            .and_then(|lines| {
                if forward {
                    lines.iter().max()
                } else {
                    lines.iter().min()
                }
            })
            .copied()
            .or(self.hunk_anchor_by_file[self.file_index])
            .unwrap_or_else(|| raw_line_at(&display_rows, self.scroll_offset));
        let hunk_starts = build_hunk_start_lines(&files[self.file_index], self.prefs.view_mode);

        let target = if forward {
            hunk_starts.iter().find(|&&line| line > current_anchor)
        } else {
            hunk_starts
                .iter()
                .rev()
                .find(|&&line| line < current_anchor)
        };

        if let Some(&line) = target {
            let max_scroll = max_scroll_for_current_file(files, self, rows);
            self.scroll_offset = display_row_for_line(&display_rows, line).min(max_scroll);
            self.focused_hunk_lines = Some(build_hunk_line_range(
                &files[self.file_index],
                line,
                self.prefs.view_mode,
            ));
            self.hunk_anchor_by_file[self.file_index] = Some(line);
            return;
        }

        // Cross-file wrap: cycle through files until we find the next/prev hunk.
        let file_count = files.len();
        if file_count <= 1 {
            return;
        }

        for step in 1..file_count {
            let next_index = if forward {
                (self.file_index + step) % file_count
            } else {
                (self.file_index + file_count - step) % file_count
            };
            let next_hunk_starts = build_hunk_start_lines(&files[next_index], self.prefs.view_mode);
            let wrap_target = if forward {
                next_hunk_starts.first()
            } else {
                next_hunk_starts.last()
            };

            if let Some(&line) = wrap_target {
                self.file_index = next_index;
                self.refresh_search_matches_for_current_file(files);
                let display_rows = self.current_display_rows(files);
                let max_scroll = max_scroll_for_current_file(files, self, rows);
                self.scroll_offset = display_row_for_line(&display_rows, line).min(max_scroll);
                self.focused_hunk_lines = Some(build_hunk_line_range(
                    &files[self.file_index],
                    line,
                    self.prefs.view_mode,
                ));
                self.hunk_anchor_by_file[self.file_index] = Some(line);
                return;
            }
        }
    }

    fn enter_search_input_mode(&mut self) {
        self.input_mode = InputMode::Search(String::new());
    }

    fn exit_search_input_mode(&mut self) {
        self.input_mode = InputMode::Normal;
    }

    fn apply_search_input(&mut self, files: &[DiffFileView], rows: u16) {
        let query = match std::mem::replace(&mut self.input_mode, InputMode::Normal) {
            InputMode::Search(buffer) => buffer,
            // Called only from the search-input arm, but stay defensive.
            other => {
                self.input_mode = other;
                return;
            }
        };
        self.search.query = query;
        self.refresh_search_matches_for_current_file(files);

        let display_rows = self.current_display_rows(files);
        let anchor_line = raw_line_at(&display_rows, self.scroll_offset);
        // Start at the first match at or after the current viewport line.
        let start_index = self.search.matches.as_ref().and_then(|matches| {
            first_match_index_from_line(&matches.line_indexes, anchor_line, true)
        });
        if let Some(start_index) = start_index
            && let Some(matches) = self.search.matches.as_mut()
        {
            matches.set_current(start_index);
        }
        self.scroll_to_current_match(files, rows);
    }

    /// Feed a keypress to the active text-input prompt (search / goto / note).
    /// Returns `Some(effect)` when a prompt consumed the key (mutating its live
    /// buffer or committing), `None` in Normal mode so the caller falls through
    /// to action dispatch.
    fn handle_input_mode(
        &mut self,
        key: KeyEvent,
        files: &[DiffFileView],
        rows: u16,
    ) -> Option<Effect> {
        if let InputMode::Goto { buffer, selected } = &mut self.input_mode {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            match key.code {
                KeyCode::Enter => {
                    // Jump to the highlighted match (not just the first).
                    let target = filtered_file_indexes(files, buffer).get(*selected).copied();
                    self.input_mode = InputMode::Normal;
                    if let Some(file_index) = target {
                        self.select_file(file_index, files);
                    }
                }
                KeyCode::Esc => self.input_mode = InputMode::Normal,
                // Arrow keys (and Ctrl-N / Ctrl-P) move the highlight within the
                // current match set, clamped. j/k are NOT used — they type into
                // the filter buffer.
                KeyCode::Down => {
                    let match_count = filtered_file_indexes(files, buffer).len();
                    if match_count > 0 {
                        *selected = (*selected + 1).min(match_count - 1);
                    }
                }
                KeyCode::Char('n') if ctrl => {
                    let match_count = filtered_file_indexes(files, buffer).len();
                    if match_count > 0 {
                        *selected = (*selected + 1).min(match_count - 1);
                    }
                }
                KeyCode::Up => *selected = selected.saturating_sub(1),
                KeyCode::Char('p') if ctrl => *selected = selected.saturating_sub(1),
                KeyCode::Backspace => {
                    let _ = buffer.pop();
                    // The match set changed — reset the highlight so it stays valid.
                    *selected = 0;
                }
                KeyCode::Char(ch) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                    buffer.push(ch);
                    *selected = 0;
                }
                _ => {}
            }
            return Some(Effect::None);
        }

        if let InputMode::Note(buffer) = &mut self.input_mode {
            match key.code {
                KeyCode::Enter => {
                    let text = std::mem::take(buffer);
                    self.input_mode = InputMode::Normal;
                    if !text.trim().is_empty() && !files.is_empty() {
                        let file = &files[self.file_index];
                        return Some(Effect::AddNote(
                            file.descriptor.identity_path().to_string(),
                            self.current_editor_line(files),
                            text,
                        ));
                    }
                }
                KeyCode::Esc => self.input_mode = InputMode::Normal,
                KeyCode::Backspace => {
                    let _ = buffer.pop();
                }
                KeyCode::Char(ch)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    buffer.push(ch);
                }
                _ => {}
            }
            return Some(Effect::None);
        }

        if let InputMode::Search(buffer) = &mut self.input_mode {
            // Ctrl-R toggles literal/regex mode, Ctrl-T toggles
            // case-sensitivity. Both take effect on the next Enter, and
            // immediately re-apply when a search is already live so the
            // preview (and any invalid-regex error) tracks the new mode.
            let toggle = match key.code {
                KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.search.regex_mode = !self.search.regex_mode;
                    true
                }
                KeyCode::Char('t') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.search.case_sensitive = !self.search.case_sensitive;
                    true
                }
                _ => false,
            };
            if toggle {
                if !self.search.query.is_empty() {
                    self.refresh_search_matches_for_current_file(files);
                    self.scroll_to_current_match(files, rows);
                }
                return Some(Effect::None);
            }

            match key.code {
                KeyCode::Backspace => {
                    let _ = buffer.pop();
                }
                KeyCode::Char(ch)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    buffer.push(ch);
                }
                KeyCode::Enter => self.apply_search_input(files, rows),
                KeyCode::Esc => self.exit_search_input_mode(),
                _ => {}
            }
            return Some(Effect::None);
        }

        None
    }

    /// Apply a resolved [`Action`] to the state, returning the side [`Effect`]
    /// (if any) for the event loop to carry out. The 30-odd arms are the body
    /// that used to live inline in `handle_keypress`.
    fn dispatch_action(&mut self, action: Action, files: &[DiffFileView], rows: u16) -> Effect {
        match action {
            Action::Quit => Effect::Quit,
            Action::PreviousFile => {
                if move_file(-1, files, self) {
                    self.refresh_search_matches_for_current_file(files);
                }
                Effect::None
            }
            Action::NextFile => {
                if move_file(1, files, self) {
                    self.refresh_search_matches_for_current_file(files);
                }
                Effect::None
            }
            Action::ScrollUp => {
                move_scroll(-1, files, self, rows);
                Effect::None
            }
            Action::ScrollDown => {
                move_scroll(1, files, self, rows);
                Effect::None
            }
            Action::PageUp => {
                let page_size = get_body_line_count(rows as usize).max(1) as isize;
                move_scroll(-page_size, files, self, rows);
                Effect::None
            }
            Action::PageDown => {
                let page_size = get_body_line_count(rows as usize).max(1) as isize;
                move_scroll(page_size, files, self, rows);
                Effect::None
            }
            Action::Top => {
                scroll_to_top(self);
                Effect::None
            }
            Action::Bottom => {
                scroll_to_bottom(files, self, rows);
                Effect::None
            }
            Action::Search => {
                self.enter_search_input_mode();
                Effect::None
            }
            Action::NextMatch => {
                self.jump_to_search_match(files, rows, true);
                Effect::None
            }
            Action::PreviousMatch => {
                self.jump_to_search_match(files, rows, false);
                Effect::None
            }
            Action::NextHunk => {
                self.jump_to_hunk(files, rows, true);
                Effect::None
            }
            Action::PreviousHunk => {
                self.jump_to_hunk(files, rows, false);
                Effect::None
            }
            Action::ToggleReviewed => {
                let toggled_index = self.file_index;
                let reviewed = self.toggle_current_file_reviewed();
                self.push_log(format!(
                    "{} {}",
                    if reviewed { "reviewed" } else { "unreviewed" },
                    files[toggled_index].descriptor.display_path
                ));
                // Marking reviewed advances to the next unreviewed file so a
                // review session is a single-key loop; un-marking stays put.
                if reviewed {
                    let file_count = files.len();
                    let next_unreviewed = (1..file_count)
                        .map(|step| (toggled_index + step) % file_count)
                        .find(|index| !self.review.reviewed_by_file[*index]);
                    if let Some(next_index) = next_unreviewed {
                        self.select_file(next_index, files);
                    }
                }
                Effect::ReviewToggled(toggled_index, reviewed)
            }
            Action::Refresh => Effect::Refresh,
            Action::ToggleView => {
                self.toggle_view_mode(files);
                Effect::None
            }
            Action::ToggleTree => {
                self.toggle_file_tree();
                Effect::None
            }
            Action::ToggleFolds => {
                self.toggle_folds(files);
                Effect::None
            }
            Action::OpenEditor => {
                let file = &files[self.file_index];
                let path = file
                    .descriptor
                    .head_path
                    .clone()
                    .unwrap_or_else(|| file.descriptor.display_path.clone());
                Effect::OpenEditor(path, self.current_editor_line(files))
            }
            Action::CopyPath => {
                Effect::CopyPath(files[self.file_index].descriptor.display_path.clone())
            }
            Action::GotoFile => {
                self.input_mode = InputMode::Goto {
                    buffer: String::new(),
                    selected: 0,
                };
                Effect::None
            }
            Action::Help => {
                self.modal = Modal::Help(0);
                Effect::None
            }
            Action::ExpandFold => {
                self.expand_first_visible_fold(files, rows);
                Effect::None
            }
            Action::TreeNarrower => {
                self.adjust_tree_width(-2);
                Effect::None
            }
            Action::TreeWider => {
                self.adjust_tree_width(2);
                Effect::None
            }
            Action::SplitLeft => {
                self.adjust_split_percent(-5);
                Effect::None
            }
            Action::SplitRight => {
                self.adjust_split_percent(5);
                Effect::None
            }
            Action::ToggleLog => {
                self.prefs.show_log = !self.prefs.show_log;
                Effect::None
            }
            Action::AddNote => {
                self.input_mode = InputMode::Note(String::new());
                Effect::None
            }
            Action::ExportNotes => Effect::ExportNotes,
            Action::BrowseCommits => Effect::BrowseCommits,
            Action::ScopeBack => Effect::ScopeBack,
            Action::ClearSearch => {
                self.clear_search();
                Effect::None
            }
            Action::ToggleOutline => {
                self.toggle_outline_overlay(files);
                Effect::None
            }
        }
    }
}

/// Number of body display rows visible at once for the given terminal height,
/// i.e. the diff viewport height after the header/footer and the event-log
/// panel are subtracted. Always at least 1.
fn visible_body_rows(app: &AppState, rows: u16) -> usize {
    get_body_line_count(rows as usize)
        .saturating_sub(app.log_rows())
        .max(1)
}

fn max_scroll_for_current_file(files: &[DiffFileView], app: &AppState, rows: u16) -> DisplayRow {
    let display_rows = app.current_display_rows(files);
    DisplayRow::new(
        display_rows
            .len()
            .saturating_sub(visible_body_rows(app, rows)),
    )
}

/// Smallest scroll offset that brings display row `target` into the viewport
/// `[offset, offset + visible)` with `margin` rows of breathing room at the
/// near edge, without scrolling further than needed.
///
/// If the target is already comfortably in view (at least `margin` from both
/// edges) the offset is unchanged. Otherwise it scrolls just enough: up so the
/// target sits `margin` from the top, or down so it sits `margin` from the
/// bottom. The result is clamped to `[0, max_scroll]`. Returns the new offset
/// and whether it differs from `current`.
fn autoscroll_offset_with_margin(
    current: DisplayRow,
    target: DisplayRow,
    visible: usize,
    margin: usize,
    max_scroll: DisplayRow,
) -> (DisplayRow, bool) {
    // Keep the margin meaningful on short viewports: never reserve so much that
    // the target could not be shown at all.
    let margin = margin.min(visible.saturating_sub(1) / 2);
    let next = if target < current + margin {
        // Above the top margin (or above the viewport entirely): pull the top up.
        target.saturating_sub(margin)
    } else if target + margin >= current + visible {
        // Below the bottom margin: push the top down so the target + margin fits.
        (target + margin + 1).saturating_sub(visible)
    } else {
        current
    };
    let next = next.min(max_scroll);
    (next, next != current)
}

/// Body-relative `[start, start+len)` row range of the vertical scrollbar
/// thumb, or `None` when the content fits (no scrollbar drawn).
///
/// Body-case wrapper over `render::scrollbar_thumb_range`, where the track
/// length equals the visible row count (`body_line_count`). Delegates to the
/// render geometry so the hit-test always matches what is drawn.
fn body_scrollbar_thumb_range(
    body_line_count: usize,
    total_rows: usize,
    scroll_offset: DisplayRow,
) -> Option<(usize, usize)> {
    crate::render::scrollbar_thumb_range(
        body_line_count,
        total_rows,
        body_line_count,
        scroll_offset.get(),
    )
}

/// True when a left mousedown at body-relative `body_row` and terminal
/// `column` lands on the body scrollbar thumb. The scrollbar occupies the
/// rightmost terminal column (`columns - 1`).
fn body_scrollbar_thumb_hit(
    column: usize,
    body_row: usize,
    columns: usize,
    body_line_count: usize,
    total_rows: usize,
    scroll_offset: DisplayRow,
) -> bool {
    if columns < 2 || column != columns - 1 {
        return false;
    }
    match body_scrollbar_thumb_range(body_line_count, total_rows, scroll_offset) {
        Some((start, len)) => body_row >= start && body_row < start + len,
        None => false,
    }
}

fn move_file(delta: isize, files: &[DiffFileView], app: &mut AppState) -> bool {
    let max_index = files.len().saturating_sub(1) as isize;
    let next_index = (app.file_index as isize + delta).clamp(0, max_index) as usize;
    if next_index != app.file_index {
        app.file_index = next_index;
        app.clear_hunk_focus();
        app.pane_offsets_by_file[app.file_index] = PaneOffsets::default();
        app.scroll_to_first_change(files);
        app.reveal_selected_in_tree(files);
        return true;
    }

    false
}

/// Scroll by `delta` display rows, clamped to `[0, max_scroll]`. Returns whether
/// the offset actually changed (callers can skip redundant work on a no-op, e.g.
/// at the top/bottom of a file).
fn move_scroll(delta: isize, files: &[DiffFileView], app: &mut AppState, rows: u16) -> bool {
    let max_scroll = max_scroll_for_current_file(files, app, rows);
    let previous_offset = app.scroll_offset;
    let next_offset = DisplayRow::new(
        (app.scroll_offset.get() as isize + delta).clamp(0, max_scroll.get() as isize) as usize,
    );
    app.scroll_offset = next_offset;
    let changed = next_offset != previous_offset;
    if changed {
        app.clear_hunk_focus();
    }
    changed
}

fn scroll_to_top(app: &mut AppState) {
    if app.scroll_offset != DisplayRow::new(0) {
        app.scroll_offset = DisplayRow::new(0);
        app.clear_hunk_focus();
    }
}

fn scroll_to_bottom(files: &[DiffFileView], app: &mut AppState, rows: u16) {
    let next_offset = max_scroll_for_current_file(files, app, rows);
    if next_offset != app.scroll_offset {
        app.scroll_offset = next_offset;
        app.clear_hunk_focus();
    }
}

fn move_horizontal(
    pane: PaneSide,
    delta: isize,
    files: &[DiffFileView],
    app: &mut AppState,
    columns: u16,
    rows: u16,
) {
    let current_file = &files[app.file_index];
    let max_lines = get_visible_line_count(current_file, app.prefs.view_mode);
    let layout = create_layout_for_mode(
        app.prefs.view_mode,
        columns,
        rows,
        max_lines,
        app.prefs.show_file_tree,
        app.prefs.tree_width.get(),
        app.prefs.split_percent.get(),
    );
    let max_offsets = get_max_pane_offsets_for_mode(app.prefs.view_mode, current_file, &layout);
    let current_offsets = &mut app.pane_offsets_by_file[app.file_index];
    let pane = if app.prefs.view_mode == ViewMode::Unified {
        PaneSide::Left
    } else {
        pane
    };

    match pane {
        PaneSide::Left => {
            current_offsets.left = (current_offsets.left as isize + delta)
                .clamp(0, max_offsets.left as isize) as usize;
        }
        PaneSide::Right => {
            current_offsets.right = (current_offsets.right as isize + delta)
                .clamp(0, max_offsets.right as isize) as usize;
        }
    }
}

/// Extract the code outline for a file from its head (right) text, keyed by the
/// head path's extension. Returns an empty list for renamed-away / deleted
/// files (no head path) or unsupported languages — the overlay treats "no
/// items" uniformly.
fn outline_items_for_file(file: &DiffFileView) -> Vec<crate::syntree::OutlineItem> {
    let Some(head_path) = file.descriptor.head_path.as_deref() else {
        return Vec::new();
    };
    let source = file.right_lines.join("\n");
    crate::syntree::extract_outline(std::path::Path::new(head_path), &source)
}

/// Map a 0-based head-file line index to the raw row index in the active view
/// that displays it. Outline jump targets are head lines; the body navigates in
/// raw rows, so this finds the row whose `right_index` equals (or is the first
/// at/after) the target head line. Falls back to clamping at the last row.
fn raw_line_for_head_line(file: &DiffFileView, view_mode: ViewMode, head_line: usize) -> RawLine {
    let rows = file.rows_for_mode(view_mode);
    let exact = rows
        .iter()
        .position(|row| row.right_index == Some(head_line));
    if let Some(index) = exact {
        return RawLine::new(index);
    }
    // No exact row (e.g. the head line sits inside a collapsed alignment) —
    // take the first row whose head index is at or beyond the target.
    let after = rows
        .iter()
        .position(|row| row.right_index.is_some_and(|index| index >= head_line));
    RawLine::new(after.unwrap_or_else(|| rows.len().saturating_sub(1)))
}

fn build_hunk_line_range(
    file: &DiffFileView,
    hunk_start: RawLine,
    view_mode: ViewMode,
) -> HashSet<RawLine> {
    // Internal walk is over bare raw indices; wrap into `RawLine` at insertion
    // so the returned set is unambiguously raw-line coordinates.
    let mut range = HashSet::new();

    if view_mode == ViewMode::Unified {
        let mut line = hunk_start.get();
        while let Some(row) = file.unified_rows.get(line) {
            if row.kind == UnifiedRowKind::Context {
                break;
            }
            range.insert(RawLine::new(line));
            line += 1;
        }
        return range;
    }

    let max_lines = file.left_lines.len().max(file.right_lines.len());
    let mut line = hunk_start.get();
    while line < max_lines {
        let is_changed = file.left_deleted_line_indexes.contains(&line)
            || file.right_added_line_indexes.contains(&line);
        if !is_changed {
            break;
        }
        range.insert(RawLine::new(line));
        line += 1;
    }
    range
}

/// Lines of standard context emitted around each change block when
/// reconstructing unified-diff text.
const DIFF_CONTEXT_LINES: usize = 3;

/// A reconstructed unified-diff hunk: the `@@ … @@` header plus its body lines
/// (each already carrying its ` `/`-`/`+` prefix and a trailing newline). Kept
/// as a distinct type so a later staging feature can stitch selected hunks back
/// into an `git apply`-able patch without re-deriving any of this.
struct ReconstructedHunk {
    old_start: usize,
    old_count: usize,
    new_start: usize,
    new_count: usize,
    body: Vec<String>,
}

impl ReconstructedHunk {
    fn render(&self) -> String {
        let mut out = format!(
            "@@ -{},{} +{},{} @@\n",
            self.old_start, self.old_count, self.new_start, self.new_count
        );
        for line in &self.body {
            out.push_str(line);
        }
        out
    }
}

/// `--- a/… ` / `+++ b/… ` header pair for a file's reconstructed diff. Uses the
/// base/head paths so renames render with the correct old → new sides, falling
/// back to the display path (and `/dev/null` for pure adds/deletes).
fn diff_file_header(file: &DiffFileView) -> String {
    let descriptor = &file.descriptor;
    let old = descriptor
        .base_path
        .as_deref()
        .map(|path| format!("a/{path}"))
        .unwrap_or_else(|| "/dev/null".to_string());
    let new = descriptor
        .head_path
        .as_deref()
        .map(|path| format!("b/{path}"))
        .unwrap_or_else(|| "/dev/null".to_string());
    format!("--- {old}\n+++ {new}\n")
}

/// A maximal run of non-context unified rows, as a half-open row range
/// `[start, end)` into `file.unified_rows`.
fn unified_change_blocks(file: &DiffFileView) -> Vec<(usize, usize)> {
    let mut blocks = Vec::new();
    let mut index = 0;
    let rows = &file.unified_rows;
    while index < rows.len() {
        if rows[index].kind == UnifiedRowKind::Context {
            index += 1;
            continue;
        }
        let start = index;
        while index < rows.len() && rows[index].kind != UnifiedRowKind::Context {
            index += 1;
        }
        blocks.push((start, index));
    }
    blocks
}

/// Reconstruct one unified-diff hunk covering the change block at unified-row
/// range `[block_start, block_end)`, padded with up to [`DIFF_CONTEXT_LINES`] of
/// surrounding context. Returns `None` if the range carries no line content.
fn reconstruct_hunk(
    file: &DiffFileView,
    block_start: usize,
    block_end: usize,
) -> Option<ReconstructedHunk> {
    let rows = &file.unified_rows;
    let first = block_start.saturating_sub(DIFF_CONTEXT_LINES);
    let last = (block_end + DIFF_CONTEXT_LINES).min(rows.len());

    let mut body = Vec::new();
    let mut old_start = None;
    let mut new_start = None;
    let mut old_count = 0;
    let mut new_count = 0;

    for row in &rows[first..last] {
        let (prefix, content, left, right) = match row.kind {
            UnifiedRowKind::Context => (
                ' ',
                row.right_index
                    .and_then(|index| file.right_lines.get(index))
                    .or_else(|| row.left_index.and_then(|index| file.left_lines.get(index))),
                row.left_index,
                row.right_index,
            ),
            UnifiedRowKind::Deleted => (
                '-',
                row.left_index.and_then(|index| file.left_lines.get(index)),
                row.left_index,
                None,
            ),
            UnifiedRowKind::Added => (
                '+',
                row.right_index
                    .and_then(|index| file.right_lines.get(index)),
                None,
                row.right_index,
            ),
            // Aligned-only kind; unified_rows never carries it.
            UnifiedRowKind::Changed => continue,
        };
        let Some(content) = content else { continue };

        if let Some(left) = left {
            old_start.get_or_insert(left + 1);
            old_count += 1;
        }
        if let Some(right) = right {
            new_start.get_or_insert(right + 1);
            new_count += 1;
        }
        body.push(format!("{prefix}{content}\n"));
    }

    if body.is_empty() {
        return None;
    }
    Some(ReconstructedHunk {
        old_start: old_start.unwrap_or(0),
        old_count,
        new_start: new_start.unwrap_or(0),
        new_count,
        body,
    })
}

/// Rebuild the whole-file unified diff (header + every hunk) from the model.
pub(crate) fn reconstruct_file_diff(file: &DiffFileView) -> String {
    let mut out = diff_file_header(file);
    for (start, end) in unified_change_blocks(file) {
        if let Some(hunk) = reconstruct_hunk(file, start, end) {
            out.push_str(&hunk.render());
        }
    }
    out
}

/// Rebuild the unified diff for just the focused hunk. `focused_raw_lines` are
/// raw row indexes in `view_mode`'s row model (the focus set carried on
/// `AppState`); they're mapped back to a content line and then to the
/// unified-row change block that contains it. Returns `None` when nothing is
/// focused or the focus can't be resolved to a change block.
pub(crate) fn reconstruct_focused_hunk(
    file: &DiffFileView,
    focused_raw_lines: &HashSet<RawLine>,
    view_mode: ViewMode,
) -> Option<String> {
    let anchor_raw = focused_raw_lines.iter().min()?.get();

    // Resolve the focused anchor to (left_content, right_content) line indexes.
    let (left_target, right_target) = match view_mode {
        ViewMode::Unified => {
            let row = file.unified_rows.get(anchor_raw)?;
            (row.left_index, row.right_index)
        }
        // Side-by-side focus indexes are line indexes shared across both panes.
        ViewMode::SideBySide => (Some(anchor_raw), Some(anchor_raw)),
    };

    let block = unified_change_blocks(file)
        .into_iter()
        .find(|&(start, end)| {
            file.unified_rows[start..end].iter().any(|row| {
                (left_target.is_some() && row.left_index == left_target)
                    || (right_target.is_some() && row.right_index == right_target)
            })
        })?;

    let header = diff_file_header(file);
    let hunk = reconstruct_hunk(file, block.0, block.1)?;
    Some(format!("{header}{}", hunk.render()))
}

fn build_search_match_line_indexes(
    file: &DiffFileView,
    matcher: &SearchMatcher,
    view_mode: ViewMode,
) -> Vec<RawLine> {
    // Index into the SAME row space the view renders and that
    // `display_row_for_line`/`is_current_match` consume: `unified_rows` for
    // Unified, `aligned_rows` for SideBySide. The aligned space inserts extra
    // rows for unbalanced hunks, so iterating file-line indices here would
    // mis-place every match below the first such hunk.
    let rows = file.rows_for_mode(view_mode);
    rows.iter()
        .enumerate()
        .filter(|(_, row)| row_matches_search(file, row, matcher))
        .map(|(index, _)| RawLine::new(index))
        .collect()
}

/// Whether a rendered row matches the query on either pane — a row carries a
/// left (deleted) and/or right (added/context) line, and a SideBySide match can
/// land on either side.
fn row_matches_search(file: &DiffFileView, row: &UnifiedRow, matcher: &SearchMatcher) -> bool {
    let left = row
        .left_index
        .and_then(|index| file.left_lines.get(index))
        .is_some_and(|line| matcher.is_match(line));
    let right = row
        .right_index
        .and_then(|index| file.right_lines.get(index))
        .is_some_and(|line| matcher.is_match(line));
    left || right
}

fn first_match_index_from_line(
    matches: &[RawLine],
    line_index: RawLine,
    forward: bool,
) -> Option<usize> {
    if matches.is_empty() {
        return None;
    }

    if forward {
        matches
            .iter()
            .position(|match_line| *match_line >= line_index)
            .or(Some(0))
    } else {
        matches
            .iter()
            .rposition(|match_line| *match_line <= line_index)
            .or(Some(matches.len().saturating_sub(1)))
    }
}

fn next_match_index(
    match_count: usize,
    current_match_index: Option<usize>,
    forward: bool,
) -> Option<usize> {
    if match_count == 0 {
        return None;
    }

    match current_match_index {
        Some(current_index) => {
            if forward {
                Some((current_index + 1) % match_count)
            } else {
                Some((current_index + match_count - 1) % match_count)
            }
        }
        None => {
            if forward {
                Some(0)
            } else {
                Some(match_count - 1)
            }
        }
    }
}

/// Resolve an Enter (or click) in the commit overlay into the pick effect.
///
/// With a range anchor set and both ends being commits, this yields a
/// [`Effect::PickCommitRange`] (anchor, endpoint). When the anchor coincides
/// with the endpoint, or no anchor is set, it falls back to a single
/// [`Effect::PickCommit`] on the highlighted item — preserving today's
/// behavior. An out-of-range selection yields [`Effect::None`].
fn commit_overlay_pick(overlay: &CommitOverlayState) -> Effect {
    let Some(endpoint) = overlay.items.get(overlay.selected).cloned() else {
        return Effect::None;
    };
    if let Some(anchor_index) = overlay.anchor
        && anchor_index != overlay.selected
        && let Some(anchor @ CommitListItem::Commit(_)) = overlay.items.get(anchor_index)
        && matches!(endpoint, CommitListItem::Commit(_))
    {
        return Effect::PickCommitRange(anchor.clone(), endpoint);
    }
    Effect::PickCommit(endpoint)
}

pub(crate) fn handle_keypress(
    key: KeyEvent,
    files: &[DiffFileView],
    app: &mut AppState,
    rows: u16,
    keybindings: &KeyBindings,
) -> Effect {
    app.notice = None;
    app.tree_viewport = get_body_line_count(rows as usize);

    if key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
    {
        return Effect::Quit;
    }

    if let Modal::Help(scroll) = &mut app.modal {
        // The help overlay scrolls (it can exceed a short terminal); j/k and
        // page keys move it, any other key dismisses (quit still quits).
        let visible = get_body_line_count(rows as usize).max(1);
        let max_scroll = crate::render::help_lines(keybindings, 1)
            .len()
            .saturating_sub(visible);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => *scroll = (*scroll + 1).min(max_scroll),
            KeyCode::PageUp => *scroll = scroll.saturating_sub(visible),
            KeyCode::PageDown => *scroll = (*scroll + visible).min(max_scroll),
            _ => {
                app.modal = Modal::None;
                if matches!(keybindings.action_for_key(key), Some(Action::Quit)) {
                    return Effect::Quit;
                }
            }
        }
        return Effect::None;
    }

    if matches!(app.modal, Modal::Outline(_)) {
        // Outline overlay: j/k (and arrows) move the symbol highlight, Enter
        // jumps the body to it (closing the overlay), Esc closes; the toggle
        // key closes too. Other keys are inert so the body stays put.
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => app.move_outline_selection(-1),
            KeyCode::Down | KeyCode::Char('j') => app.move_outline_selection(1),
            KeyCode::PageUp => {
                app.move_outline_selection(-(get_body_line_count(rows as usize) as isize))
            }
            KeyCode::PageDown => {
                app.move_outline_selection(get_body_line_count(rows as usize) as isize)
            }
            KeyCode::Enter => app.jump_to_selected_outline_symbol(files, rows),
            KeyCode::Esc => app.modal = Modal::None,
            _ => {
                if matches!(keybindings.action_for_key(key), Some(Action::ToggleOutline)) {
                    app.modal = Modal::None;
                }
            }
        }
        return Effect::None;
    }

    if let Modal::Commits(overlay) = &mut app.modal {
        // Modal: navigation moves the highlight, Space marks/clears a range
        // anchor, Enter applies (single commit, or the anchored span), Esc
        // clears the anchor then closes; the browse key closes. Other keys
        // are inert.
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                overlay.selected = overlay.selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let last_index = overlay.items.len().saturating_sub(1);
                overlay.selected = overlay.selected.saturating_add(1).min(last_index);
            }
            KeyCode::Char(' ') | KeyCode::Char('v') => {
                // Toggle the range anchor on the highlighted row. Pressing it
                // again (on the same or any row) clears it. The `Original`
                // (restore) entry can't bound a range, so it never anchors.
                let on_commit = matches!(
                    overlay.items.get(overlay.selected),
                    Some(CommitListItem::Commit(_))
                );
                overlay.anchor = match overlay.anchor {
                    Some(_) => None,
                    None if on_commit => Some(overlay.selected),
                    None => None,
                };
            }
            KeyCode::Enter => {
                let result = commit_overlay_pick(overlay);
                app.modal = Modal::None;
                return result;
            }
            KeyCode::Esc => {
                // Esc clears a live anchor first (keeping the overlay open), so
                // a single Esc undoes a mismark; a second Esc closes.
                if overlay.anchor.is_some() {
                    overlay.anchor = None;
                } else {
                    app.modal = Modal::None;
                }
            }
            _ => {
                if matches!(keybindings.action_for_key(key), Some(Action::BrowseCommits)) {
                    app.modal = Modal::None;
                }
                // Back works from inside the picker too (the empty state keeps
                // it open, so this is the only way to reach it there).
                if matches!(keybindings.action_for_key(key), Some(Action::ScopeBack)) {
                    app.modal = Modal::None;
                    return Effect::ScopeBack;
                }
            }
        }
        return Effect::None;
    }

    if let Some(effect) = app.handle_input_mode(key, files, rows) {
        return effect;
    }

    // Normal-mode Esc clears an applied search (query, matches, indicator);
    // the same is also available as the bindable `clear_search` action.
    if matches!(key.code, KeyCode::Esc) && app.clear_search() {
        return Effect::None;
    }

    if files.is_empty() {
        return match keybindings.action_for_key(key) {
            Some(Action::Quit) => Effect::Quit,
            Some(Action::Refresh) => Effect::Refresh,
            Some(Action::ScopeBack) => Effect::ScopeBack,
            _ => Effect::None,
        };
    }

    // Copy diff text to the clipboard. These keys aren't part of the bindable
    // action table (config.rs is owned by another lane), so they're matched
    // here directly: `ctrl-y` copies the whole-file diff, `Y` the focused hunk
    // (falling back to the whole file when no hunk is focused).
    if matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y'))
        && key.modifiers.contains(KeyModifiers::CONTROL)
    {
        return Effect::CopyDiff("file diff", reconstruct_file_diff(&files[app.file_index]));
    }
    if matches!(key.code, KeyCode::Char('Y')) && !key.modifiers.contains(KeyModifiers::CONTROL) {
        let file = &files[app.file_index];
        return match app
            .focused_hunk_lines
            .as_ref()
            .and_then(|lines| reconstruct_focused_hunk(file, lines, app.prefs.view_mode))
        {
            Some(text) => Effect::CopyDiff("hunk", text),
            None => Effect::CopyDiff("file diff", reconstruct_file_diff(file)),
        };
    }

    match keybindings.action_for_key(key) {
        Some(action) => app.dispatch_action(action, files, rows),
        None => Effect::None,
    }
}

pub(crate) fn handle_mouse(
    mouse: MouseEvent,
    files: &[DiffFileView],
    app: &mut AppState,
    columns: u16,
    rows: u16,
) -> Effect {
    // An open modal/overlay captures the mouse: the wheel scrolls the overlay,
    // a click picks/closes it, and every body event is SWALLOWED. Without this,
    // wheel/click events fell through and mutated body state hidden under the
    // overlay (scroll offset, fold expansion, file selection) — a correctness
    // bug, since the body isn't even visible.
    if app.modal_is_open() {
        return handle_modal_mouse(mouse, app, rows);
    }

    if files.is_empty() {
        return Effect::None;
    }

    let current_file = &files[app.file_index];
    let max_lines = get_visible_line_count(current_file, app.prefs.view_mode);
    let layout = create_layout_for_mode(
        app.prefs.view_mode,
        columns,
        rows,
        max_lines,
        app.prefs.show_file_tree,
        app.prefs.tree_width.get(),
        app.prefs.split_percent.get(),
    );
    app.tree_viewport = layout.body_line_count;

    let row = mouse.row as usize;
    let column = mouse.column as usize;

    // Divider dragging works even when the pointer strays out of the body.
    match mouse.kind {
        MouseEventKind::Up(MouseButton::Left) => {
            app.drag_target = None;
        }
        MouseEventKind::Drag(MouseButton::Left) => match app.drag_target {
            Some(DragTarget::TreeDivider) => {
                app.prefs.tree_width = TreeWidth::new(column);
                return Effect::None;
            }
            Some(DragTarget::PaneDivider) => {
                let body_start = layout.left_pane_start_column;
                let body_width = layout.columns.saturating_sub(body_start).max(1);
                let relative = column.saturating_sub(body_start);
                app.prefs.split_percent = SplitPercent::new(relative * 100 / body_width);
                return Effect::None;
            }
            Some(DragTarget::ScrollbarThumb) => {
                // Map the pointer's body row to a scroll offset proportionally:
                // dragging the thumb from the top of the body to the bottom
                // sweeps the whole document. Lane C's scrollbar (C5) initiates
                // this drag via `begin_scrollbar_drag` on a thumb mousedown.
                let body_top = layout.body_start_row;
                let body_height = layout.body_line_count.max(1);
                let relative = row
                    .saturating_sub(body_top)
                    .min(body_height.saturating_sub(1));
                let max_scroll = max_scroll_for_current_file(files, app, rows);
                app.scroll_offset = DisplayRow::new(
                    (relative * max_scroll.get()) / body_height.saturating_sub(1).max(1),
                );
                app.clear_hunk_focus();
                return Effect::None;
            }
            None => {}
        },
        MouseEventKind::Down(MouseButton::Left)
            if row >= layout.body_start_row && row <= layout.body_end_row =>
        {
            // Grab the scrollbar thumb: a mousedown in the rightmost column
            // whose body row falls inside the drawn thumb starts a drag. Checked
            // before the dividers so the rightmost column always wins.
            let body_row = row - layout.body_start_row;
            let total_rows = app.current_display_rows(files).len();
            if body_scrollbar_thumb_hit(
                column,
                body_row,
                layout.columns,
                layout.body_line_count,
                total_rows,
                app.scroll_offset,
            ) {
                app.begin_scrollbar_drag();
                return Effect::None;
            }
            // Grab a divider: the tree separator column, or the pane
            // separator gap in side-by-side view.
            if layout.tree_width > 0 && column == layout.tree_width {
                app.drag_target = Some(DragTarget::TreeDivider);
                return Effect::None;
            }
            if app.prefs.view_mode == ViewMode::SideBySide
                && column > layout.left_pane_end_column
                && column < layout.right_pane_start_column
            {
                app.drag_target = Some(DragTarget::PaneDivider);
                return Effect::None;
            }
        }
        _ => {}
    }

    if row < layout.body_start_row || row > layout.body_end_row {
        return Effect::None;
    }

    // Click in the tree column selects that file.
    if layout.tree_width > 0
        && column < layout.tree_width
        && matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
    {
        let tree_rows = build_tree_rows_collapsed(files, app.goto_filter(), &app.collapsed_dirs);
        // Map the click through the tree's own scroll offset (what the renderer drew).
        let clicked_row = app.tree_scroll() + (row - layout.body_start_row);
        match tree_rows.get(clicked_row) {
            Some(TreeRow::File { file_index }) => app.select_file(*file_index, files),
            // Click a directory header to collapse/expand its files.
            Some(TreeRow::Directory { path }) if !app.collapsed_dirs.remove(path) => {
                app.collapsed_dirs.insert(path.clone());
            }
            Some(TreeRow::Directory { .. }) => {}
            None => {}
        }
        return Effect::None;
    }

    // Click on a fold marker expands that fold.
    if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left)) {
        let display_rows = app.current_display_rows(files);
        let clicked = app.scroll_offset + (row - layout.body_start_row);
        if let Some(crate::fold::BodyRow::Fold { first, .. }) = display_rows.get(clicked.get()) {
            app.expand_fold(*first);
            return Effect::None;
        }
    }

    let hovered_pane = get_pane_for_column_in_mode(app.prefs.view_mode, column, &layout);

    match mouse.kind {
        MouseEventKind::ScrollUp => {
            if layout.tree_width > 0 && column < layout.tree_width {
                // Scroll the tree as its own list — selection and the open diff
                // stay put.
                app.scroll_tree(-(MOUSE_WHEEL_SCROLL_LINES as isize), files);
            } else if mouse.modifiers.contains(KeyModifiers::SHIFT) {
                if let Some(pane) = hovered_pane {
                    move_horizontal(
                        pane,
                        -(MOUSE_WHEEL_HORIZONTAL_COLUMNS as isize),
                        files,
                        app,
                        columns,
                        rows,
                    );
                }
            } else {
                move_scroll(-(MOUSE_WHEEL_SCROLL_LINES as isize), files, app, rows);
            }
        }
        MouseEventKind::ScrollDown => {
            if layout.tree_width > 0 && column < layout.tree_width {
                app.scroll_tree(MOUSE_WHEEL_SCROLL_LINES as isize, files);
            } else if mouse.modifiers.contains(KeyModifiers::SHIFT) {
                if let Some(pane) = hovered_pane {
                    move_horizontal(
                        pane,
                        MOUSE_WHEEL_HORIZONTAL_COLUMNS as isize,
                        files,
                        app,
                        columns,
                        rows,
                    );
                }
            } else {
                move_scroll(MOUSE_WHEEL_SCROLL_LINES as isize, files, app, rows);
            }
        }
        MouseEventKind::ScrollLeft => {
            if let Some(pane) = hovered_pane {
                move_horizontal(
                    pane,
                    -(MOUSE_WHEEL_HORIZONTAL_COLUMNS as isize),
                    files,
                    app,
                    columns,
                    rows,
                );
            }
        }
        MouseEventKind::ScrollRight => {
            if let Some(pane) = hovered_pane {
                move_horizontal(
                    pane,
                    MOUSE_WHEEL_HORIZONTAL_COLUMNS as isize,
                    files,
                    app,
                    columns,
                    rows,
                );
            }
        }
        _ => {}
    }

    Effect::None
}

/// Mouse handling while a modal/overlay is open. The wheel scrolls the overlay,
/// a left click picks a commit (commit overlay) or dismisses (help / a click
/// off the commit list), and all other events are swallowed so nothing leaks
/// through to the hidden body. Returns the effect a commit pick produces.
fn handle_modal_mouse(mouse: MouseEvent, app: &mut AppState, rows: u16) -> Effect {
    let body_line_count = get_body_line_count(rows as usize).max(1);
    match mouse.kind {
        MouseEventKind::ScrollUp => {
            if app.is_help_visible() {
                app.scroll_help(-(MOUSE_WHEEL_SCROLL_LINES as isize));
            } else if app.outline_overlay_view().is_some() {
                app.move_outline_selection(-1);
            } else {
                app.move_commit_selection(-1);
            }
        }
        MouseEventKind::ScrollDown => {
            if app.is_help_visible() {
                app.scroll_help(MOUSE_WHEEL_SCROLL_LINES as isize);
            } else if app.outline_overlay_view().is_some() {
                app.move_outline_selection(1);
            } else {
                app.move_commit_selection(1);
            }
        }
        MouseEventKind::Down(MouseButton::Left) => {
            if app.is_help_visible() || app.outline_overlay_view().is_some() {
                // A click outside a list item dismisses the help / outline
                // overlay (the outline has no clickable rows yet — keyboard
                // drives the jump).
                app.close_modal();
            } else if let Some(effect) = app.pick_commit_at_row(mouse.row as usize, body_line_count)
            {
                return effect;
            }
            // A click off the commit list leaves the overlay open (matches the
            // keyboard: only Enter/Esc/browse-key dismiss it).
        }
        _ => {}
    }
    Effect::None
}

#[cfg(test)]
mod tests {
    use super::{
        AppState, SearchMatcher, autoscroll_offset_with_margin, build_search_match_line_indexes,
        next_match_index, reconstruct_file_diff, reconstruct_focused_hunk,
    };
    use crate::coords::{DisplayRow, RawLine};

    /// Test helper: compile a literal, case-insensitive matcher (the default
    /// search mode) for `query`.
    fn literal_matcher(query: &str) -> SearchMatcher {
        SearchMatcher::compile(query, false, true).expect("literal pattern always compiles")
    }
    use crate::model::{
        DiffFileDescriptor, DiffFileView, FileContentSource, PaneOffsets, ViewMode,
    };
    use std::collections::HashSet;

    fn aligned_rows_for_test(
        left_len: usize,
        right_len: usize,
        left_deleted: &std::collections::HashSet<usize>,
        right_added: &std::collections::HashSet<usize>,
    ) -> Vec<crate::model::UnifiedRow> {
        use crate::model::{UnifiedRow, UnifiedRowKind};
        // Test fixtures pair lines by index, so row i shows left[i] / right[i]
        // and is Changed when either side marks index i.
        (0..left_len.max(right_len))
            .map(|index| UnifiedRow {
                kind: if left_deleted.contains(&index) || right_added.contains(&index) {
                    UnifiedRowKind::Changed
                } else {
                    UnifiedRowKind::Context
                },
                left_index: (index < left_len).then_some(index),
                right_index: (index < right_len).then_some(index),
            })
            .collect()
    }

    fn create_test_file(left_lines: &[&str], right_lines: &[&str]) -> DiffFileView {
        DiffFileView {
            descriptor: DiffFileDescriptor {
                raw_status: "M".to_string(),
                display_path: "src/main.rs".to_string(),
                base_path: Some("src/main.rs".to_string()),
                head_path: Some("src/main.rs".to_string()),
                base_source: FileContentSource::Commit,
                head_source: FileContentSource::Commit,
            },
            review_key: "key".to_string(),
            left_lines: left_lines.iter().map(|line| line.to_string()).collect(),
            right_lines: right_lines.iter().map(|line| line.to_string()).collect(),
            left_language: Some("rust".to_string()),
            right_language: Some("rust".to_string()),
            left_deleted_line_indexes: HashSet::new(),
            right_added_line_indexes: HashSet::new(),
            left_max_content_length: 0,
            right_max_content_length: 0,
            unified_rows: Vec::new(),
            aligned_rows: aligned_rows_for_test(
                left_lines.len(),
                right_lines.len(),
                &HashSet::new(),
                &HashSet::new(),
            ),
            left_line_emphasis: std::collections::HashMap::new(),
            right_line_emphasis: std::collections::HashMap::new(),
        }
    }

    fn create_test_file_with_hunks(
        left_lines: &[&str],
        right_lines: &[&str],
        left_deleted: &[usize],
        right_added: &[usize],
    ) -> DiffFileView {
        let mut file = create_test_file(left_lines, right_lines);
        file.left_deleted_line_indexes = left_deleted.iter().copied().collect();
        file.right_added_line_indexes = right_added.iter().copied().collect();
        file.aligned_rows = aligned_rows_for_test(
            file.left_lines.len(),
            file.right_lines.len(),
            &file.left_deleted_line_indexes,
            &file.right_added_line_indexes,
        );
        file
    }

    fn rust_source_lines() -> Vec<&'static str> {
        vec![
            "struct Point {",     // 0
            "    x: i32,",        // 1
            "}",                  // 2
            "",                   // 3
            "fn area() -> i32 {", // 4
            "    0",              // 5
            "}",                  // 6
        ]
    }

    #[test]
    fn outline_overlay_toggles_open_and_closed() {
        let lines = rust_source_lines();
        let file = create_test_file(&lines, &lines);
        let files = vec![file];
        let mut app = AppState::new(files.len(), vec![false], ViewMode::SideBySide);

        assert!(app.outline_overlay_view().is_none());
        app.toggle_outline_overlay(&files);
        // Extracted the two Rust definitions from the head text.
        let (items, _, _) = app.outline_overlay_view().expect("overlay open");
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["Point", "area"]);

        // Toggling again closes it.
        app.toggle_outline_overlay(&files);
        assert!(app.outline_overlay_view().is_none());
    }

    #[test]
    fn outline_jump_scrolls_body_to_symbol_line() {
        // A function defined deep in a long file, so the jump must actually
        // scroll (a short file fits the viewport and clamps to 0).
        let body: Vec<String> = (0..200).map(|i| format!("// pad {i}")).collect();
        let mut lines = vec!["// header"];
        for line in &body {
            lines.push(line.as_str());
        }
        lines.push("fn deep() -> i32 {"); // defined far down
        lines.push("    1");
        lines.push("}");
        let def_line = lines.len() - 3; // 0-based head line of `fn deep`

        let file = create_test_file(&lines, &lines);
        let files = vec![file];
        let mut app = AppState::new(files.len(), vec![false], ViewMode::SideBySide);
        // Folding off so display rows == raw rows == head lines for this fixture.
        app.prefs.fold_unchanged = false;

        app.toggle_outline_overlay(&files);
        let (items, _, _) = app.outline_overlay_view().expect("overlay open");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "deep");
        app.jump_to_selected_outline_symbol(&files, 24);

        // The overlay closed and the body scrolled toward the def line (minus
        // the context margin), clamped to the file's max scroll. Either way the
        // jump moved the viewport (non-zero) and the def line is now visible.
        assert!(app.outline_overlay_view().is_none());
        let target = def_line.saturating_sub(super::FILE_SWITCH_CONTEXT_LINES);
        let max_scroll = super::max_scroll_for_current_file(&files, &app, 24);
        assert_eq!(app.scroll_offset, DisplayRow::new(target).min(max_scroll));
        assert!(app.scroll_offset.get() > 0, "jump should scroll the body");
        assert!(
            app.scroll_offset.get() <= def_line,
            "the definition line stays at or below the top of the viewport"
        );
    }

    #[test]
    fn outline_overlay_opens_empty_for_unsupported_language() {
        let mut file = create_test_file(&["hello"], &["hello"]);
        file.descriptor.head_path = Some("notes.txt".to_string());
        let files = vec![file];
        let mut app = AppState::new(files.len(), vec![false], ViewMode::SideBySide);

        app.toggle_outline_overlay(&files);
        let (items, _, _) = app.outline_overlay_view().expect("overlay open");
        assert!(items.is_empty(), "unsupported file yields an empty outline");
    }

    #[test]
    fn search_matches_include_left_and_right_panes() {
        let file = create_test_file(
            &["alpha", "left-hit", "gamma"],
            &["one", "two", "right-hit"],
        );

        let left_matches =
            build_search_match_line_indexes(&file, &literal_matcher("left"), ViewMode::SideBySide);
        let right_matches =
            build_search_match_line_indexes(&file, &literal_matcher("right"), ViewMode::SideBySide);

        assert_eq!(left_matches, vec![RawLine::new(1)]);
        assert_eq!(right_matches, vec![RawLine::new(2)]);
    }

    #[test]
    fn case_insensitive_default_matches_mixed_case() {
        let file = create_test_file(&["Hello World"], &["HELLO world"]);
        // Default search is case-insensitive: a lowercase query hits both panes.
        let matcher = SearchMatcher::compile("hello", false, true).unwrap();
        assert_eq!(
            build_search_match_line_indexes(&file, &matcher, ViewMode::SideBySide),
            vec![RawLine::new(0)]
        );
        // Case-sensitive toggle: lowercase query no longer matches.
        let sensitive = SearchMatcher::compile("hello", false, false).unwrap();
        assert!(
            build_search_match_line_indexes(&file, &sensitive, ViewMode::SideBySide).is_empty()
        );
    }

    #[test]
    fn regex_mode_matches_pattern_and_literal_escapes() {
        let file = create_test_file(&["fn add(x)", "let y = 1;"], &["fn add(x)", "no"]);
        // Regex mode: word-boundary pattern matches the fn line only.
        let regex = SearchMatcher::compile(r"fn \w+\(", true, true).unwrap();
        assert_eq!(
            build_search_match_line_indexes(&file, &regex, ViewMode::SideBySide),
            vec![RawLine::new(0)]
        );
        // Literal mode escapes regex metacharacters: "(x)" is a substring search,
        // not a capture group (which would still match, but the point is that
        // the unbalanced ")(" below is a *literal* string, not a regex error).
        let literal = SearchMatcher::compile(")(", false, true).unwrap();
        let paren_file = create_test_file(&[")( weird"], &[")( weird"]);
        assert_eq!(
            build_search_match_line_indexes(&paren_file, &literal, ViewMode::SideBySide),
            vec![RawLine::new(0)]
        );
        // The same pattern in regex mode is an error (unbalanced paren).
        assert!(SearchMatcher::compile(")(", true, true).is_err());
    }

    #[test]
    fn invalid_regex_keeps_prior_matches_and_sets_error() {
        let files = vec![create_test_file(&["needle one"], &["needle two"])];
        let mut app = AppState::new(1, vec![false], ViewMode::SideBySide);
        app.search.regex_mode = true;

        // First, a valid pattern lands one match.
        app.search.query = "needle".to_string();
        app.refresh_search_matches_for_current_file(&files);
        assert_eq!(app.search.matches.as_ref().unwrap().len(), 1);
        assert!(app.search.error.is_none());

        // Then an invalid pattern: prior matcher + matches stay, error is set.
        app.search.query = "needle(".to_string();
        app.refresh_search_matches_for_current_file(&files);
        assert!(app.search.error.is_some());
        assert_eq!(app.search.matches.as_ref().unwrap().len(), 1);
        assert!(app.search.matcher.is_some());

        // A subsequent valid pattern clears the error.
        app.search.query = "two".to_string();
        app.refresh_search_matches_for_current_file(&files);
        assert!(app.search.error.is_none());
        assert_eq!(app.search.matches.as_ref().unwrap().len(), 1);
    }

    #[test]
    fn apply_search_jumps_to_nearest_match_from_cursor() {
        // Three matching lines spread out; cursor parked past the first.
        let lines = &["match a", "x", "x", "match b", "x", "x", "match c"];
        let files = vec![create_test_file(lines, lines)];
        let mut app = AppState::new(1, vec![false], ViewMode::SideBySide);
        // Park the viewport at row 3 (the "match b" line) before applying.
        app.scroll_offset = DisplayRow::new(3);
        app.input_mode = super::InputMode::Search("match".to_string());
        app.apply_search_input(&files, 40);

        // The first jump lands on the match at/after the cursor (index 1, "b"),
        // not match #0.
        assert_eq!(app.search.matches.as_ref().unwrap().current, 1);
        assert_eq!(app.current_search_match_line(), Some(RawLine::new(3)));
    }

    #[test]
    fn next_match_index_wraps_both_directions() {
        assert_eq!(next_match_index(3, Some(2), true), Some(0));
        assert_eq!(next_match_index(3, Some(0), false), Some(2));
        assert_eq!(next_match_index(3, None, true), Some(0));
        assert_eq!(next_match_index(3, None, false), Some(2));
    }

    #[test]
    fn reviewed_toggle_updates_reviewed_count() {
        let mut app = AppState {
            file_index: 1,
            scroll_offset: DisplayRow::new(0),
            pane_offsets_by_file: vec![PaneOffsets::default(), PaneOffsets::default()],
            hunk_anchor_by_file: vec![None, None],
            review: super::ReviewState {
                reviewed_by_file: vec![false, false],
                changed_since_review_by_file: vec![false, false],
                reviewed_count: 0,
            },
            input_mode: super::InputMode::Normal,
            search: super::SearchState::default(),
            focused_hunk_lines: None,
            prefs: super::ViewPrefs {
                view_mode: ViewMode::SideBySide,
                show_file_tree: false,
                fold_unchanged: true,
                tree_width: crate::render::TreeWidth::default(),
                split_percent: crate::render::SplitPercent::default(),
                show_log: false,
            },
            drag_target: None,
            expanded_folds_by_file: vec![HashSet::new(), HashSet::new()],
            collapsed_dirs: HashSet::new(),
            tree_scroll: 0,
            tree_viewport: 0,
            notice: None,
            modal: super::Modal::None,
            log_entries: std::collections::VecDeque::new(),
            session_start: std::time::Instant::now(),
            caches: super::Caches::default(),
        };

        let first = app.toggle_current_file_reviewed();
        let second = app.toggle_current_file_reviewed();

        assert!(first);
        assert!(!second);
        assert_eq!(app.reviewed_count(), 0);
    }

    fn with_unified_rows(mut file: DiffFileView) -> DiffFileView {
        use crate::model::{UnifiedRow, UnifiedRowKind};
        // context(0,0), deleted(1), added(1), context(2,2)
        file.unified_rows = vec![
            UnifiedRow {
                kind: UnifiedRowKind::Context,
                left_index: Some(0),
                right_index: Some(0),
            },
            UnifiedRow {
                kind: UnifiedRowKind::Deleted,
                left_index: Some(1),
                right_index: None,
            },
            UnifiedRow {
                kind: UnifiedRowKind::Added,
                left_index: None,
                right_index: Some(1),
            },
            UnifiedRow {
                kind: UnifiedRowKind::Context,
                left_index: Some(2),
                right_index: Some(2),
            },
        ];
        file
    }

    #[test]
    fn unified_search_matches_displayed_row_text() {
        let file = with_unified_rows(create_test_file(
            &["alpha", "old-line", "tail"],
            &["alpha", "new-line", "tail"],
        ));

        // Deleted row shows base text, added row shows head text.
        assert_eq!(
            build_search_match_line_indexes(&file, &literal_matcher("old-line"), ViewMode::Unified),
            vec![RawLine::new(1)]
        );
        assert_eq!(
            build_search_match_line_indexes(&file, &literal_matcher("new-line"), ViewMode::Unified),
            vec![RawLine::new(2)]
        );
        assert_eq!(
            build_search_match_line_indexes(&file, &literal_matcher("alpha"), ViewMode::Unified),
            vec![RawLine::new(0)]
        );
    }

    #[test]
    fn sidebyside_search_indexes_aligned_rows_not_file_lines() {
        use crate::model::{UnifiedRow, UnifiedRowKind};
        // An insertion shifts "tail" to aligned-row 2 while its file-line index
        // is 1 (left) / 2 (right). Matches must be in aligned-ROW space (what
        // the view renders and `display_row_for_line` consumes), not file-line
        // space — the regression the old `0..max_lines` loop produced.
        let mut file = create_test_file(&["alpha", "tail"], &["alpha", "inserted", "tail"]);
        file.aligned_rows = vec![
            UnifiedRow {
                kind: UnifiedRowKind::Context,
                left_index: Some(0),
                right_index: Some(0),
            },
            UnifiedRow {
                kind: UnifiedRowKind::Added,
                left_index: None,
                right_index: Some(1),
            },
            UnifiedRow {
                kind: UnifiedRowKind::Context,
                left_index: Some(1),
                right_index: Some(2),
            },
        ];

        assert_eq!(
            build_search_match_line_indexes(&file, &literal_matcher("tail"), ViewMode::SideBySide),
            vec![RawLine::new(2)],
            "match must be the aligned-row index, not the file-line index"
        );
        assert_eq!(
            build_search_match_line_indexes(
                &file,
                &literal_matcher("inserted"),
                ViewMode::SideBySide
            ),
            vec![RawLine::new(1)],
        );
    }

    #[test]
    fn reconstruct_file_diff_emits_header_hunk_and_prefixes() {
        let file = with_unified_rows(create_test_file(
            &["alpha", "old-line", "tail"],
            &["alpha", "new-line", "tail"],
        ));
        let diff = reconstruct_file_diff(&file);

        assert!(diff.starts_with("--- a/src/main.rs\n+++ b/src/main.rs\n"));
        // One change block (deleted+added), padded with the surrounding context.
        assert!(diff.contains("@@ -1,3 +1,3 @@\n"));
        assert!(diff.contains(" alpha\n"));
        assert!(diff.contains("-old-line\n"));
        assert!(diff.contains("+new-line\n"));
        assert!(diff.contains(" tail\n"));
    }

    #[test]
    fn reconstruct_focused_hunk_returns_single_hunk() {
        let file = with_unified_rows(create_test_file(
            &["alpha", "old-line", "tail"],
            &["alpha", "new-line", "tail"],
        ));
        // Unified focus indexes are unified_rows indexes; row 1 is the deletion.
        let focus: HashSet<RawLine> = [RawLine::new(1), RawLine::new(2)].into_iter().collect();

        let hunk = reconstruct_focused_hunk(&file, &focus, ViewMode::Unified).unwrap();
        assert!(hunk.starts_with("--- a/src/main.rs\n+++ b/src/main.rs\n"));
        assert!(hunk.contains("-old-line\n"));
        assert!(hunk.contains("+new-line\n"));
        // Exactly one hunk header.
        assert_eq!(hunk.matches("@@ ").count(), 1);
    }

    #[test]
    fn search_wraps_to_next_file_with_match() {
        let mut first = create_test_file(&["needle here"], &["needle here"]);
        first.descriptor.display_path = "a.rs".to_string();
        let mut second = create_test_file(&["nothing"], &["nothing"]);
        second.descriptor.display_path = "b.rs".to_string();
        let mut third = create_test_file(&["also needle"], &["also needle"]);
        third.descriptor.display_path = "c.rs".to_string();
        let files = vec![first, second, third];

        let mut app = AppState::new(3, vec![false; 3], ViewMode::SideBySide);
        app.search.query = "needle".to_string();
        app.refresh_search_matches_for_current_file(&files);
        // refresh leaves the cursor at the single match (current == 0).
        assert_eq!(app.search.matches.as_ref().unwrap().len(), 1);
        assert_eq!(app.search.matches.as_ref().unwrap().current, 0);

        // n at the last match of file 0 hops over file 1 to file 2.
        app.jump_to_search_match(&files, 40, true);
        assert_eq!(app.file_index, 2);
        assert_eq!(app.search.matches.as_ref().unwrap().current, 0);

        // N at the first match hops backwards to file 0.
        app.jump_to_search_match(&files, 40, false);
        assert_eq!(app.file_index, 0);
    }

    #[test]
    fn unified_hunk_navigation_targets_changed_rows() {
        let files = vec![with_unified_rows(create_test_file(
            &["alpha", "old-line", "tail"],
            &["alpha", "new-line", "tail"],
        ))];
        let mut app = AppState::new(1, vec![false], ViewMode::Unified);

        app.jump_to_hunk(&files, 40, true);

        // Hunk starts at row 1 (first non-context) and spans rows 1-2.
        let focused = app.focused_hunk_lines.expect("hunk should be focused");
        assert!(focused.contains(&RawLine::new(1)));
        assert!(focused.contains(&RawLine::new(2)));
        assert!(!focused.contains(&RawLine::new(0)));
        assert!(!focused.contains(&RawLine::new(3)));
    }

    #[test]
    fn file_switch_focuses_first_change_with_context() {
        // Change at line 10 of the second file; switching there should land
        // 3 lines above it, not at the top.
        let lines: Vec<String> = (0..20).map(|i| format!("line-{i}")).collect();
        let line_refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let unchanged = create_test_file(&["a"], &["a"]);
        let changed = create_test_file_with_hunks(&line_refs, &line_refs, &[10], &[10]);
        let files = vec![unchanged, changed];

        let mut app = AppState::new(2, vec![false, false], ViewMode::SideBySide);
        super::move_file(1, &files, &mut app);

        assert_eq!(app.file_index, 1);
        // Folding on (default): display rows are [fold(0-6), 7, 8, 9, 10, ...],
        // so the change at raw line 10 sits at display row 4; minus 3 context.
        assert_eq!(app.scroll_offset, DisplayRow::new(1));

        // Folding off: raw line space, change at 10 minus 3 context.
        let mut app = AppState::new(2, vec![false, false], ViewMode::SideBySide);
        app.prefs.fold_unchanged = false;
        super::move_file(1, &files, &mut app);
        assert_eq!(app.scroll_offset, DisplayRow::new(7));
    }

    #[test]
    fn file_switch_without_changes_stays_at_top() {
        let files = vec![
            create_test_file_with_hunks(&["a"], &["A"], &[0], &[0]),
            create_test_file(&["x", "y"], &["x", "y"]),
        ];

        let mut app = AppState::new(2, vec![false, false], ViewMode::SideBySide);
        super::move_file(1, &files, &mut app);

        assert_eq!(app.scroll_offset, DisplayRow::new(0));
    }

    #[test]
    fn review_toggle_advances_to_next_unreviewed_file() {
        use crossterm::event::{KeyCode, KeyEvent};

        let files = vec![
            create_test_file(&["a"], &["a"]),
            create_test_file(&["b"], &["b"]),
            create_test_file(&["c"], &["c"]),
        ];
        let mut app = AppState::new(3, vec![false, true, false], ViewMode::SideBySide);
        let keybindings = crate::config::KeyBindings::default();

        let outcome = super::handle_keypress(
            KeyEvent::from(KeyCode::Char('r')),
            &files,
            &mut app,
            40,
            &keybindings,
        );

        // File 0 marked reviewed; file 1 already reviewed, so we land on 2.
        assert!(matches!(outcome, super::Effect::ReviewToggled(0, true)));
        assert_eq!(app.file_index, 2);

        // Everything reviewed now: marking the last file has nowhere to go.
        let outcome = super::handle_keypress(
            KeyEvent::from(KeyCode::Char('r')),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        let _ = outcome;
        assert_eq!(app.file_index, 2);
    }

    #[test]
    fn goto_mode_filters_and_selects_first_match() {
        use crossterm::event::{KeyCode, KeyEvent};

        let mut alpha = create_test_file(&["a"], &["a"]);
        alpha.descriptor.display_path = "src/alpha.rs".to_string();
        let mut beta = create_test_file(&["b"], &["b"]);
        beta.descriptor.display_path = "src/beta.rs".to_string();
        let files = vec![alpha, beta];

        let mut app = AppState::new(2, vec![false, false], ViewMode::SideBySide);
        let keybindings = crate::config::KeyBindings::default();

        super::handle_keypress(
            KeyEvent::from(KeyCode::Char('t')),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        assert!(app.is_goto_input_mode());

        for ch in "beta".chars() {
            super::handle_keypress(
                KeyEvent::from(KeyCode::Char(ch)),
                &files,
                &mut app,
                40,
                &keybindings,
            );
        }
        assert_eq!(app.goto_filter(), "beta");

        super::handle_keypress(
            KeyEvent::from(KeyCode::Enter),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        assert!(!app.is_goto_input_mode());
        assert_eq!(app.file_index, 1);
    }

    #[test]
    fn goto_mode_escape_cancels_without_moving() {
        use crossterm::event::{KeyCode, KeyEvent};

        let files = vec![create_test_file(&["a"], &["a"])];
        let mut app = AppState::new(1, vec![false], ViewMode::SideBySide);
        let keybindings = crate::config::KeyBindings::default();

        super::handle_keypress(
            KeyEvent::from(KeyCode::Char('t')),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        super::handle_keypress(
            KeyEvent::from(KeyCode::Esc),
            &files,
            &mut app,
            40,
            &keybindings,
        );

        assert!(!app.is_goto_input_mode());
        assert_eq!(app.file_index, 0);
    }

    /// Build three same-directory files so a one-letter filter ("s") keeps all
    /// three in the filtered match set, letting arrow navigation pick a
    /// non-first match.
    fn goto_three_files() -> Vec<DiffFileView> {
        let mut a = create_test_file(&["a"], &["a"]);
        a.descriptor.display_path = "src/alpha.rs".to_string();
        let mut b = create_test_file(&["b"], &["b"]);
        b.descriptor.display_path = "src/bravo.rs".to_string();
        let mut c = create_test_file(&["c"], &["c"]);
        c.descriptor.display_path = "src/charlie.rs".to_string();
        vec![a, b, c]
    }

    #[test]
    fn goto_arrow_down_selects_and_enter_jumps_to_highlighted_match() {
        use crossterm::event::{KeyCode, KeyEvent};

        let files = goto_three_files();
        let mut app = AppState::new(3, vec![false; 3], ViewMode::SideBySide);
        let keybindings = crate::config::KeyBindings::default();

        super::handle_keypress(
            KeyEvent::from(KeyCode::Char('t')),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        // Filter that keeps all three (all under src/).
        super::handle_keypress(
            KeyEvent::from(KeyCode::Char('s')),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        assert_eq!(app.goto_filter(), "s");
        // Highlight starts on the first match.
        assert_eq!(app.goto_selected_file_index(&files), Some(0));

        // Arrow down twice -> third match highlighted, render reflects it.
        super::handle_keypress(
            KeyEvent::from(KeyCode::Down),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        super::handle_keypress(
            KeyEvent::from(KeyCode::Down),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        assert_eq!(app.goto_selected_file_index(&files), Some(2));

        // Enter jumps to the highlighted (non-first) match and exits goto mode.
        super::handle_keypress(
            KeyEvent::from(KeyCode::Enter),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        assert!(!app.is_goto_input_mode());
        assert_eq!(app.file_index, 2);
    }

    #[test]
    fn goto_arrow_selection_is_clamped_to_match_set() {
        use crossterm::event::{KeyCode, KeyEvent};

        let files = goto_three_files();
        let mut app = AppState::new(3, vec![false; 3], ViewMode::SideBySide);
        let keybindings = crate::config::KeyBindings::default();

        super::handle_keypress(
            KeyEvent::from(KeyCode::Char('t')),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        super::handle_keypress(
            KeyEvent::from(KeyCode::Char('s')),
            &files,
            &mut app,
            40,
            &keybindings,
        );

        // Up at the top clamps to 0.
        super::handle_keypress(
            KeyEvent::from(KeyCode::Up),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        assert_eq!(app.goto_selected_file_index(&files), Some(0));

        // Five downs clamp to the last match (index 2 of 3).
        for _ in 0..5 {
            super::handle_keypress(
                KeyEvent::from(KeyCode::Down),
                &files,
                &mut app,
                40,
                &keybindings,
            );
        }
        assert_eq!(app.goto_selected_file_index(&files), Some(2));
    }

    #[test]
    fn goto_editing_filter_resets_selection() {
        use crossterm::event::{KeyCode, KeyEvent};

        let files = goto_three_files();
        let mut app = AppState::new(3, vec![false; 3], ViewMode::SideBySide);
        let keybindings = crate::config::KeyBindings::default();

        super::handle_keypress(
            KeyEvent::from(KeyCode::Char('t')),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        super::handle_keypress(
            KeyEvent::from(KeyCode::Char('s')),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        // Move selection off the first match.
        super::handle_keypress(
            KeyEvent::from(KeyCode::Down),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        super::handle_keypress(
            KeyEvent::from(KeyCode::Down),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        assert_eq!(app.goto_selected_file_index(&files), Some(2));

        // Typing another char must clamp/reset selection back to the first match
        // so it stays valid against the new (possibly smaller) match set.
        super::handle_keypress(
            KeyEvent::from(KeyCode::Char('r')),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        assert_eq!(app.goto_filter(), "sr");
        assert_eq!(app.goto_selected_file_index(&files), Some(0));

        // Backspace edits also reset.
        super::handle_keypress(
            KeyEvent::from(KeyCode::Down),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        super::handle_keypress(
            KeyEvent::from(KeyCode::Backspace),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        assert_eq!(app.goto_filter(), "s");
        assert_eq!(app.goto_selected_file_index(&files), Some(0));
    }

    #[test]
    fn toggle_view_mode_flips_and_clears_hunk_focus() {
        let files = vec![with_unified_rows(create_test_file(
            &["alpha", "old-line", "tail"],
            &["alpha", "new-line", "tail"],
        ))];
        let mut app = AppState::new(1, vec![false], ViewMode::SideBySide);
        app.focused_hunk_lines = Some([RawLine::new(1)].into_iter().collect());

        app.toggle_view_mode(&files);

        assert_eq!(app.prefs.view_mode, ViewMode::Unified);
        assert!(app.focused_hunk_lines.is_none());

        app.toggle_view_mode(&files);
        assert_eq!(app.prefs.view_mode, ViewMode::SideBySide);
    }

    #[test]
    fn rebuilt_preserves_position_for_matching_path() {
        let mut first = create_test_file(&["a"], &["A"]);
        first.descriptor.display_path = "src/first.rs".to_string();
        let mut second = create_test_file(&["b"], &["B"]);
        second.descriptor.display_path = "src/second.rs".to_string();

        let mut previous = AppState::new(2, vec![false, false], ViewMode::SideBySide);
        previous.file_index = 1;
        previous.scroll_offset = DisplayRow::new(7);

        // After rebuild the previously-selected file moved to index 0.
        let mut moved_second = second.clone();
        moved_second.review_key = "changed".to_string();
        let new_files = vec![moved_second, first.clone()];

        let state = AppState::rebuilt(
            &previous,
            &new_files,
            vec![false, false],
            Some("src/second.rs"),
        );

        assert_eq!(state.file_index, 0);
        assert_eq!(state.scroll_offset, DisplayRow::new(7));
    }

    #[test]
    fn rebuilt_falls_back_to_first_file_when_path_disappears() {
        let file = create_test_file(&["a"], &["A"]);
        let mut previous = AppState::new(3, vec![false, false, false], ViewMode::SideBySide);
        previous.file_index = 2;
        previous.scroll_offset = DisplayRow::new(11);

        let state = AppState::rebuilt(&previous, &[file], vec![false], Some("gone.rs"));

        assert_eq!(state.file_index, 0);
        assert_eq!(state.scroll_offset, DisplayRow::new(0));
    }

    #[test]
    fn rebuilt_handles_empty_file_list() {
        let previous = AppState::new(1, vec![false], ViewMode::SideBySide);
        let state = AppState::rebuilt(&previous, &[], vec![], Some("src/main.rs"));

        assert_eq!(state.file_index, 0);
        assert_eq!(state.reviewed_count(), 0);
    }

    fn commit_items(count: usize) -> Vec<super::CommitListItem> {
        (0..count)
            .map(|index| {
                super::CommitListItem::Commit(crate::git::CommitEntry {
                    short_sha: format!("sha{index}"),
                    subject: format!("subject {index}"),
                    relative_time: "now".to_string(),
                })
            })
            .collect()
    }

    #[test]
    fn commit_overlay_opens_on_first_commit_skipping_restore_row() {
        let mut app = AppState::new(1, vec![false], ViewMode::SideBySide);
        let mut items = vec![super::CommitListItem::Original {
            label: "working tree".to_string(),
        }];
        items.extend(commit_items(3));
        app.open_commit_overlay(items);
        // Selection starts on the first real commit (index 1, past the restore
        // row), so Space marks a range immediately on first load.
        assert_eq!(app.commit_overlay_view().unwrap().1, 1);
    }

    #[test]
    fn commit_overlay_navigation_clamps_and_applies_selection() {
        use crossterm::event::{KeyCode, KeyEvent};

        let files = vec![create_test_file(&["a"], &["a"])];
        let mut app = AppState::new(1, vec![false], ViewMode::SideBySide);
        let keybindings = crate::config::KeyBindings::default();

        // 'b' requests the overlay; the event loop supplies the items.
        let outcome = super::handle_keypress(
            KeyEvent::from(KeyCode::Char('b')),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        assert!(matches!(outcome, super::Effect::BrowseCommits));

        app.open_commit_overlay(commit_items(3));

        // k at the top stays clamped at 0.
        super::handle_keypress(
            KeyEvent::from(KeyCode::Char('k')),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        assert_eq!(app.commit_overlay_view().unwrap().1, 0);

        // j / down move; the end is clamped.
        for _ in 0..5 {
            super::handle_keypress(
                KeyEvent::from(KeyCode::Down),
                &files,
                &mut app,
                40,
                &keybindings,
            );
        }
        assert_eq!(app.commit_overlay_view().unwrap().1, 2);

        super::handle_keypress(
            KeyEvent::from(KeyCode::Up),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        assert_eq!(app.commit_overlay_view().unwrap().1, 1);

        // Enter applies the highlighted entry and closes the overlay.
        let outcome = super::handle_keypress(
            KeyEvent::from(KeyCode::Enter),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        assert!(app.commit_overlay_view().is_none());
        match outcome {
            super::Effect::PickCommit(super::CommitListItem::Commit(entry)) => {
                assert_eq!(entry.short_sha, "sha1")
            }
            other => panic!("expected picked commit, got {other:?}"),
        }
    }

    #[test]
    fn commit_overlay_space_marks_range_and_enter_emits_span() {
        use crossterm::event::{KeyCode, KeyEvent};

        let files = vec![create_test_file(&["a"], &["a"])];
        let keybindings = crate::config::KeyBindings::default();
        let press = |app: &mut AppState, code: KeyCode| {
            super::handle_keypress(KeyEvent::from(code), &files, app, 40, &keybindings)
        };

        // --- Forward: anchor at top (sha0), move down to sha2, Enter --------
        let mut app = AppState::new(1, vec![false], ViewMode::SideBySide);
        app.open_commit_overlay(commit_items(3));
        assert_eq!(app.commit_overlay_anchor(), None);
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(
            app.commit_overlay_anchor(),
            Some(0),
            "space marks the anchor"
        );
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        // Anchor stays put while the highlight moves to the endpoint.
        assert_eq!(app.commit_overlay_anchor(), Some(0));
        assert_eq!(app.commit_overlay_view().unwrap().1, 2);
        let outcome = press(&mut app, KeyCode::Enter);
        assert!(app.commit_overlay_view().is_none());
        match outcome {
            super::Effect::PickCommitRange(
                super::CommitListItem::Commit(anchor),
                super::CommitListItem::Commit(endpoint),
            ) => {
                assert_eq!(anchor.short_sha, "sha0");
                assert_eq!(endpoint.short_sha, "sha2");
            }
            other => panic!("expected range pick, got {other:?}"),
        }

        // --- Reversed: anchor at bottom, move up; (anchor, endpoint) order --
        let mut app = AppState::new(1, vec![false], ViewMode::SideBySide);
        app.open_commit_overlay(commit_items(3));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down); // highlight sha2
        press(&mut app, KeyCode::Char('v')); // 'v' also marks
        assert_eq!(app.commit_overlay_anchor(), Some(2));
        press(&mut app, KeyCode::Up); // highlight sha1
        let outcome = press(&mut app, KeyCode::Enter);
        match outcome {
            super::Effect::PickCommitRange(
                super::CommitListItem::Commit(anchor),
                super::CommitListItem::Commit(endpoint),
            ) => {
                // The effect carries (anchor, endpoint) as marked — git resolves
                // older/newer regardless, so reversed selection is preserved
                // here without normalization.
                assert_eq!(anchor.short_sha, "sha2");
                assert_eq!(endpoint.short_sha, "sha1");
            }
            other => panic!("expected reversed range pick, got {other:?}"),
        }

        // --- No anchor: Enter is still a single-commit pick ----------------
        let mut app = AppState::new(1, vec![false], ViewMode::SideBySide);
        app.open_commit_overlay(commit_items(3));
        press(&mut app, KeyCode::Down);
        let outcome = press(&mut app, KeyCode::Enter);
        match outcome {
            super::Effect::PickCommit(super::CommitListItem::Commit(entry)) => {
                assert_eq!(entry.short_sha, "sha1");
            }
            other => panic!("expected single pick, got {other:?}"),
        }

        // --- Anchor == endpoint: degrades to a single-commit pick ----------
        let mut app = AppState::new(1, vec![false], ViewMode::SideBySide);
        app.open_commit_overlay(commit_items(3));
        press(&mut app, KeyCode::Char(' ')); // anchor sha0, highlight sha0
        let outcome = press(&mut app, KeyCode::Enter);
        match outcome {
            super::Effect::PickCommit(super::CommitListItem::Commit(entry)) => {
                assert_eq!(entry.short_sha, "sha0");
            }
            other => panic!("expected single pick for zero-width range, got {other:?}"),
        }
    }

    #[test]
    fn commit_overlay_space_and_escape_clear_the_anchor() {
        use crossterm::event::{KeyCode, KeyEvent};

        let files = vec![create_test_file(&["a"], &["a"])];
        let keybindings = crate::config::KeyBindings::default();
        let press = |app: &mut AppState, code: KeyCode| {
            super::handle_keypress(KeyEvent::from(code), &files, app, 40, &keybindings)
        };

        let mut app = AppState::new(1, vec![false], ViewMode::SideBySide);
        app.open_commit_overlay(commit_items(3));

        // Space marks, Space again clears (toggle).
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.commit_overlay_anchor(), Some(0));
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.commit_overlay_anchor(), None, "second space clears");

        // Re-mark, then Esc clears the anchor but keeps the overlay open; a
        // second Esc closes it.
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.commit_overlay_anchor(), Some(0));
        press(&mut app, KeyCode::Esc);
        assert!(
            app.commit_overlay_view().is_some(),
            "first Esc keeps the overlay open"
        );
        assert_eq!(app.commit_overlay_anchor(), None, "first Esc clears anchor");
        press(&mut app, KeyCode::Esc);
        assert!(app.commit_overlay_view().is_none(), "second Esc closes");
    }

    #[test]
    fn commit_overlay_makes_other_keys_inert_and_closes_on_escape_or_b() {
        use crossterm::event::{KeyCode, KeyEvent};

        let files = vec![create_test_file(&["a"], &["a"])];
        let mut app = AppState::new(1, vec![false], ViewMode::SideBySide);
        let keybindings = crate::config::KeyBindings::default();
        app.open_commit_overlay(commit_items(2));

        // Quit key is inert while the overlay is open.
        let outcome = super::handle_keypress(
            KeyEvent::from(KeyCode::Char('q')),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        assert!(!matches!(outcome, super::Effect::Quit));
        assert!(app.commit_overlay_view().is_some());

        // Esc closes without applying.
        super::handle_keypress(
            KeyEvent::from(KeyCode::Esc),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        assert!(app.commit_overlay_view().is_none());

        // b also closes without applying.
        app.open_commit_overlay(commit_items(2));
        let outcome = super::handle_keypress(
            KeyEvent::from(KeyCode::Char('b')),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        assert!(app.commit_overlay_view().is_none());
        assert!(matches!(outcome, super::Effect::None));
    }

    #[test]
    fn scope_back_dispatches_from_normal_mode_overlay_and_empty_state() {
        use crossterm::event::{KeyCode, KeyEvent};

        let files = vec![create_test_file(&["a"], &["a"])];
        let mut app = AppState::new(1, vec![false], ViewMode::SideBySide);
        let keybindings = crate::config::KeyBindings::default();

        // Normal mode: backspace requests a scope back.
        let outcome = super::handle_keypress(
            KeyEvent::from(KeyCode::Backspace),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        assert!(matches!(outcome, super::Effect::ScopeBack));

        // From inside the commit overlay: closes it and requests a scope back.
        app.open_commit_overlay(commit_items(2));
        let outcome = super::handle_keypress(
            KeyEvent::from(KeyCode::Char('-')),
            &files,
            &mut app,
            40,
            &keybindings,
        );
        assert!(app.commit_overlay_view().is_none());
        assert!(matches!(outcome, super::Effect::ScopeBack));

        // Empty file list (the empty state): still dispatches.
        let outcome = super::handle_keypress(
            KeyEvent::from(KeyCode::Backspace),
            &[],
            &mut app,
            40,
            &keybindings,
        );
        assert!(matches!(outcome, super::Effect::ScopeBack));
    }

    #[test]
    fn jump_to_hunk_advances_when_file_fits_viewport() {
        let files = vec![
            create_test_file_with_hunks(&["a", "b", "c"], &["a", "B", "c"], &[1], &[1]),
            create_test_file_with_hunks(&["x", "y", "z"], &["x", "Y", "z"], &[1], &[1]),
        ];

        let mut app = AppState::new(files.len(), vec![false; files.len()], ViewMode::SideBySide);

        app.jump_to_hunk(&files, 40, true);
        assert_eq!(app.file_index, 0);
        assert_eq!(app.scroll_offset, DisplayRow::new(0));

        app.jump_to_hunk(&files, 40, true);
        assert_eq!(app.file_index, 1);
    }

    #[test]
    fn help_overlay_scrolls_then_dismisses() {
        use crossterm::event::{KeyCode, KeyEvent};

        let files = vec![create_test_file(&["a"], &["a"])];
        let mut app = AppState::new(1, vec![false], ViewMode::SideBySide);
        let keybindings = crate::config::KeyBindings::default();
        // A short viewport so the keymap overflows and scrolling is meaningful.
        let rows = 10;
        let press = |code, app: &mut AppState| {
            super::handle_keypress(KeyEvent::from(code), &files, app, rows, &keybindings);
        };

        press(KeyCode::Char('?'), &mut app);
        assert!(app.is_help_visible());
        assert_eq!(app.help_scroll(), 0);

        press(KeyCode::Char('j'), &mut app);
        assert_eq!(app.help_scroll(), 1);
        press(KeyCode::Char('k'), &mut app);
        assert_eq!(app.help_scroll(), 0);
        // Up at the top stays clamped.
        press(KeyCode::Char('k'), &mut app);
        assert_eq!(app.help_scroll(), 0);

        // Any non-scroll key dismisses.
        press(KeyCode::Esc, &mut app);
        assert!(!app.is_help_visible());
    }

    fn mouse(kind: super::MouseEventKind, row: u16, column: u16) -> super::MouseEvent {
        super::MouseEvent {
            kind,
            row,
            column,
            modifiers: super::KeyModifiers::NONE,
        }
    }

    #[test]
    fn mouse_wheel_scrolls_commit_overlay_not_hidden_body() {
        use super::{MouseButton, MouseEventKind};

        // A tall file so a body wheel event would change scroll if it leaked.
        let lines: Vec<String> = (0..40).map(|index| format!("line {index}")).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let files = vec![create_test_file(&refs, &refs)];
        let mut app = AppState::new(1, vec![false], ViewMode::SideBySide);
        app.scroll_offset = DisplayRow::new(5);
        app.open_commit_overlay(commit_items(4));

        // Wheel down moves the overlay selection, not the body scroll.
        super::handle_mouse(
            mouse(MouseEventKind::ScrollDown, 5, 5),
            &files,
            &mut app,
            80,
            24,
        );
        assert_eq!(app.commit_overlay_view().unwrap().1, 1);
        assert_eq!(
            app.scroll_offset,
            DisplayRow::new(5),
            "body scroll must not change under overlay"
        );

        // A body left-click is swallowed (no fold/file mutation, overlay stays).
        let effect = super::handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 10, 5),
            &files,
            &mut app,
            80,
            24,
        );
        assert!(matches!(effect, super::Effect::None));
        assert!(app.commit_overlay_view().is_some());
    }

    #[test]
    fn mouse_wheel_over_tree_scrolls_tree_not_selection() {
        use super::MouseEventKind;

        // Enough files that the tree exceeds the body viewport and can scroll.
        let mut files: Vec<DiffFileView> =
            (0..30).map(|_| create_test_file(&["a"], &["a"])).collect();
        for (index, file) in files.iter_mut().enumerate() {
            file.descriptor.display_path = format!("src/file_{index:02}.rs");
            file.descriptor.head_path = Some(format!("src/file_{index:02}.rs"));
        }
        let mut app = AppState::new(30, vec![false; 30], ViewMode::SideBySide);
        app.prefs.show_file_tree = true;
        app.prefs.tree_width = super::TreeWidth::new(30);

        // Wheel down in the tree column scrolls the tree — selection and the
        // open diff stay put.
        super::handle_mouse(
            mouse(MouseEventKind::ScrollDown, 5, 3),
            &files,
            &mut app,
            80,
            24,
        );
        assert_eq!(
            app.file_index, 0,
            "tree wheel must not change the selection"
        );
        assert_eq!(
            app.scroll_offset,
            DisplayRow::new(0),
            "tree wheel must not scroll the body"
        );
        assert!(app.tree_scroll() > 0, "tree wheel should scroll the tree");

        // Wheel back up moves toward the top.
        let scrolled = app.tree_scroll();
        super::handle_mouse(
            mouse(MouseEventKind::ScrollUp, 5, 3),
            &files,
            &mut app,
            80,
            24,
        );
        assert!(app.tree_scroll() < scrolled);

        // Selecting a file off-screen reveals it. Selecting the last file
        // scrolls the tree down to show it; then selecting the first scrolls
        // back up — selection drives the offset, not the other way around.
        app.select_file(files.len() - 1, &files);
        let at_bottom = app.tree_scroll();
        assert!(
            at_bottom > 0,
            "revealing the last file scrolls the tree down"
        );
        app.select_file(0, &files);
        assert!(
            app.tree_scroll() < at_bottom,
            "revealing the first file scrolls the tree back up"
        );
    }

    #[test]
    fn mouse_click_on_commit_row_picks_it() {
        use super::{MouseButton, MouseEventKind};

        let files = vec![create_test_file(&["a"], &["a"])];
        let mut app = AppState::new(1, vec![false], ViewMode::SideBySide);
        app.open_commit_overlay(commit_items(3));

        // Three header rows; the first item sits at row 3.
        let effect = super::handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 4, 10),
            &files,
            &mut app,
            80,
            24,
        );
        match effect {
            super::Effect::PickCommit(super::CommitListItem::Commit(entry)) => {
                assert_eq!(entry.short_sha, "sha1");
            }
            other => panic!("expected picked commit, got {other:?}"),
        }
        assert!(app.commit_overlay_view().is_none());
    }

    #[test]
    fn scrollbar_thumb_drag_maps_row_to_scroll() {
        use super::{MouseButton, MouseEventKind};

        let lines: Vec<String> = (0..60).map(|index| format!("line {index}")).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let files = vec![create_test_file(&refs, &refs)];
        let mut app = AppState::new(1, vec![false], ViewMode::SideBySide);

        // C5's scrollbar would call this on a thumb mousedown.
        app.begin_scrollbar_drag();

        // Dragging to the bottom of the body sweeps to max scroll; releasing
        // ends the drag.
        super::handle_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 200, 79),
            &files,
            &mut app,
            80,
            24,
        );
        assert!(
            app.scroll_offset > DisplayRow::new(0),
            "thumb drag should move the body scroll"
        );
        super::handle_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 200, 79),
            &files,
            &mut app,
            80,
            24,
        );
    }

    #[test]
    fn thumb_hit_is_rightmost_column_inside_range() {
        // 100 rows of content, 10 visible: thumb starts at the track top when
        // not scrolled.
        assert!(super::body_scrollbar_thumb_hit(
            79,
            0,
            80,
            10,
            100,
            DisplayRow::new(0)
        ));
        // Wrong column (not the rightmost) misses.
        assert!(!super::body_scrollbar_thumb_hit(
            40,
            0,
            80,
            10,
            100,
            DisplayRow::new(0)
        ));
        // A row below the thumb misses.
        assert!(!super::body_scrollbar_thumb_hit(
            79,
            9,
            80,
            10,
            100,
            DisplayRow::new(0)
        ));
        // Content fits the viewport: no scrollbar, so nothing hits.
        assert!(!super::body_scrollbar_thumb_hit(
            79,
            0,
            80,
            10,
            8,
            DisplayRow::new(0)
        ));
    }

    #[test]
    fn thumb_mousedown_enters_scrollbar_drag() {
        use super::{DragTarget, MouseButton, MouseEventKind};

        let lines: Vec<String> = (0..60).map(|index| format!("line {index}")).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let files = vec![create_test_file(&refs, &refs)];
        let mut app = AppState::new(1, vec![false], ViewMode::SideBySide);

        assert_eq!(app.drag_target, None);

        // body_start_row is 3 (2 header rows + the divider); at scroll 0 the
        // thumb sits at body_row 0. Column 79 is the rightmost (scrollbar)
        // column for an 80-wide terminal.
        super::handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 3, 79),
            &files,
            &mut app,
            80,
            24,
        );
        assert_eq!(
            app.drag_target,
            Some(DragTarget::ScrollbarThumb),
            "mousedown on the thumb should begin a scrollbar drag"
        );

        // A subsequent drag toward the bottom moves the scroll, and mouseup
        // ends the drag.
        super::handle_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 200, 79),
            &files,
            &mut app,
            80,
            24,
        );
        assert!(app.scroll_offset > DisplayRow::new(0));
        super::handle_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 200, 79),
            &files,
            &mut app,
            80,
            24,
        );
        assert_eq!(app.drag_target, None);
    }

    /// A `lines`-row file with no folding, so display rows map 1:1 to raw lines
    /// and viewport math is deterministic.
    fn tall_unfolded_app(lines: usize) -> (Vec<DiffFileView>, AppState) {
        let text: Vec<String> = (0..lines).map(|index| format!("line {index}")).collect();
        let refs: Vec<&str> = text.iter().map(String::as_str).collect();
        let files = vec![create_test_file(&refs, &refs)];
        let mut app = AppState::new(1, vec![false], ViewMode::SideBySide);
        app.prefs.fold_unchanged = false;
        (files, app)
    }

    #[test]
    fn autoscroll_offset_with_margin_leaves_visible_target_untouched() {
        // Target at row 10, viewport [5, 25), margin 3 → 5 is comfortably in
        // view (10 is ≥3 from both edges), so no movement.
        let (next, changed) = autoscroll_offset_with_margin(
            DisplayRow::new(5),
            DisplayRow::new(10),
            20,
            3,
            DisplayRow::new(1000),
        );
        assert_eq!(next, DisplayRow::new(5));
        assert!(!changed);
    }

    #[test]
    fn autoscroll_offset_with_margin_scrolls_up_with_margin() {
        // Target above the viewport: top pulled to target - margin.
        let (next, changed) = autoscroll_offset_with_margin(
            DisplayRow::new(50),
            DisplayRow::new(12),
            20,
            3,
            DisplayRow::new(1000),
        );
        assert_eq!(next, DisplayRow::new(9));
        assert!(changed);
    }

    #[test]
    fn autoscroll_offset_with_margin_scrolls_down_with_margin() {
        // Target below the viewport [0, 20): scroll so target + margin fits at
        // the bottom. target 30, margin 3 → top = 30 + 3 + 1 - 20 = 14.
        let (next, changed) = autoscroll_offset_with_margin(
            DisplayRow::new(0),
            DisplayRow::new(30),
            20,
            3,
            DisplayRow::new(1000),
        );
        assert_eq!(next, DisplayRow::new(14));
        assert!(changed);
        // The target sits exactly `margin` rows from the bottom edge.
        assert_eq!(30 - next.get(), 20 - 1 - 3);
    }

    #[test]
    fn autoscroll_offset_with_margin_clamps_to_max_scroll() {
        let (next, changed) = autoscroll_offset_with_margin(
            DisplayRow::new(0),
            DisplayRow::new(30),
            20,
            3,
            DisplayRow::new(8),
        );
        assert_eq!(next, DisplayRow::new(8));
        assert!(changed);
    }

    #[test]
    fn anchor_scroll_across_resize_keeps_top_line_when_growing() {
        // Tall enough that raw line 20 can still sit at the top under the grown
        // viewport (rows=30 → body 24 → max_scroll 100-24 = 76 ≥ 20).
        let (files, mut app) = tall_unfolded_app(100);
        app.scroll_offset = DisplayRow::new(20);
        let anchor_before =
            super::raw_line_at(&app.current_display_rows(&files), app.scroll_offset);

        // Grow the terminal. The same content line stays at the top — offset is
        // unchanged because it still fits within the new max_scroll.
        let changed = app.anchor_scroll_across_resize(&files, 30);

        let anchor_after = super::raw_line_at(&app.current_display_rows(&files), app.scroll_offset);
        assert_eq!(anchor_after, anchor_before);
        assert_eq!(app.scroll_offset, DisplayRow::new(20));
        assert!(!changed, "line 20 still fits, so offset is unchanged");
    }

    #[test]
    fn anchor_scroll_across_resize_clamps_when_growth_exceeds_content() {
        let (files, mut app) = tall_unfolded_app(40);
        app.scroll_offset = DisplayRow::new(35);
        // A tall terminal whose viewport exceeds what's left below line 35:
        // the offset must clamp down to the new max_scroll, not stay at 35.
        let changed = app.anchor_scroll_across_resize(&files, 60);
        let max_scroll = super::max_scroll_for_current_file(&files, &app, 60);
        assert_eq!(app.scroll_offset, max_scroll);
        assert!(changed);
    }

    #[test]
    fn anchor_scroll_across_resize_is_noop_on_empty() {
        let mut app = AppState::new(0, vec![], ViewMode::SideBySide);
        assert!(!app.anchor_scroll_across_resize(&[], 40));
    }

    #[test]
    fn autoscroll_to_line_with_margin_brings_offscreen_line_into_view() {
        let (files, mut app) = tall_unfolded_app(60);
        app.scroll_offset = DisplayRow::new(0);
        // Raw line 40 is well below a ~17-row viewport at rows=24.
        let changed = app.autoscroll_to_line_with_margin(&files, RawLine::new(40), 24);
        assert!(changed);
        let display_rows = app.current_display_rows(&files);
        let visible = super::visible_body_rows(&app, 24);
        let target = super::display_row_for_line(&display_rows, RawLine::new(40));
        // Target is now within the viewport.
        assert!(target >= app.scroll_offset && target < app.scroll_offset + visible);
    }

    #[test]
    fn autoscroll_to_line_with_margin_noop_when_already_visible() {
        let (files, mut app) = tall_unfolded_app(60);
        app.scroll_offset = DisplayRow::new(10);
        // Raw line 15 is comfortably inside [10, 10+visible).
        let changed = app.autoscroll_to_line_with_margin(&files, RawLine::new(15), 24);
        assert!(!changed);
        assert_eq!(app.scroll_offset, DisplayRow::new(10));
    }
}

//! Frame rendering and layout math.
//!
//! Renders a ratatui frame from a borrowed [`crate::app::AppState`], the active
//! file views, and a [`RenderCtx`] holding the session-owned inputs that don't
//! live in `AppState`. Computes the [`FrameLayout`], resolves syntax spans
//! through the highlight cache over the visible column window, and draws — via
//! `render_header` / `render_body_rows` / `render_footer` plus the help and
//! commit overlays — the header (hunk counter, scope/changed flags), the body
//! (side-by-side or unified, with the tree sidebar), the log panel, and the
//! footer.

mod decoration;
mod layout;
mod theme;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

// Re-export the layout geometry types and clamped-offset newtypes so existing
// `render::FrameLayout` / `render::TreeWidth` / `render::SplitPercent` import
// paths (notably from `app.rs`) resolve unchanged after the extraction.
use decoration::{Decoration, DecorationSet, LineDecoration, compose_spans};
pub(crate) use layout::{
    FrameLayout, SPLIT_PERCENT_MAX, SPLIT_PERCENT_MIN, SplitPercent, TREE_WIDTH_MAX,
    TREE_WIDTH_MIN, TreeWidth,
};
pub(crate) use theme::adjust_color;
use theme::ui_theme;

use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use std::sync::{LazyLock, OnceLock};
use syntect::highlighting::{Theme, ThemeSet};

use regex::Regex;

use crate::{
    app::{AppState, CommitListItem, SearchMatcher},
    config::{Action, KeyBindings},
    coords::{DisplayRow, RawLine},
    fold::{BodyRow, build_hunk_start_lines, raw_line_at},
    highlight::{HighlightCache, Side, StyledRanges},
    model::{
        DiffFileView, LineHighlightKind, LineNumber, PaneOffsets, PaneSide, ResolvedComparison,
        ThemeMode, UnifiedRow, UnifiedRowKind, ViewMode,
    },
    syntree::OutlineItem,
    text::{
        char_display_width, char_range_to_column_range, column_range_to_char_range, display_width,
        fit_line, normalize_content, pad_to_width, slice_columns,
    },
    tree::{
        TreeRow, build_tree_rows_collapsed, file_name, filtered_file_matches,
        tree_scroll_for_selection,
    },
};

/// Scrollbar glyphs: a solid block for the thumb, a light vertical line for the
/// track. Both are single-column so they slot into the existing grid without
/// shifting any content width.
const SCROLLBAR_THUMB: &str = "\u{2588}"; // █
const SCROLLBAR_TRACK: &str = "\u{2502}"; // │

const HEADER_LINE_COUNT: usize = 2;
const FOOTER_LINE_COUNT: usize = 2;
const FRAME_DIVIDER_LINE_COUNT: usize = 2;
const MIN_BODY_LINE_COUNT: usize = 3;
const PANE_SEPARATOR: &str = " | ";
const TREE_SEPARATOR: &str = "│";
const TREE_MIN_COLUMNS: usize = 80;
const DARK_THEME_CANDIDATES: &[&str] = &[
    "base16-ocean.dark",
    "base16-eighties.dark",
    "base16-mocha.dark",
    "Solarized (dark)",
];
const LIGHT_THEME_CANDIDATES: &[&str] =
    &["InspiredGitHub", "Solarized (light)", "base16-ocean.light"];

static THEME_SET: LazyLock<ThemeSet> = LazyLock::new(ThemeSet::load_defaults);
static THEME_MODE_OVERRIDE: OnceLock<ThemeMode> = OnceLock::new();
pub(crate) static THEME: LazyLock<Theme> = LazyLock::new(|| {
    let prefer_dark_theme = should_prefer_dark_theme();
    let candidates = if prefer_dark_theme {
        DARK_THEME_CANDIDATES
    } else {
        LIGHT_THEME_CANDIDATES
    };

    candidates
        .iter()
        .find_map(|name| THEME_SET.themes.get(*name).cloned())
        .or_else(|| {
            if prefer_dark_theme {
                LIGHT_THEME_CANDIDATES
                    .iter()
                    .find_map(|name| THEME_SET.themes.get(*name).cloned())
            } else {
                DARK_THEME_CANDIDATES
                    .iter()
                    .find_map(|name| THEME_SET.themes.get(*name).cloned())
            }
        })
        .or_else(|| THEME_SET.themes.values().next().cloned())
        .expect("syntect should always provide at least one default theme")
});

#[derive(Clone, Debug)]
pub(crate) struct RenderFrameOutput {
    pub(crate) lines: Vec<Line<'static>>,
    pub(crate) max_scroll: DisplayRow,
    pub(crate) clamped_pane_offsets: PaneOffsets,
}

fn parse_terminal_palette_index(value: &str) -> Option<usize> {
    value.trim().parse::<usize>().ok()
}

pub(crate) fn set_theme_mode_override(mode: ThemeMode) {
    let _ = THEME_MODE_OVERRIDE.set(mode);
}

pub(super) fn should_prefer_dark_theme() -> bool {
    if let Some(mode) = THEME_MODE_OVERRIDE.get() {
        match mode {
            ThemeMode::Dark => return true,
            ThemeMode::Light => return false,
            ThemeMode::Auto => {}
        }
    }

    if let Ok(value) = std::env::var("SCRY_THEME") {
        match value.trim().to_ascii_lowercase().as_str() {
            "dark" => return true,
            "light" => return false,
            _ => {}
        }
    }

    if let Ok(value) = std::env::var("COLORFGBG") {
        let background_index = value
            .split([';', ':'])
            .next_back()
            .and_then(parse_terminal_palette_index);

        if let Some(index) = background_index {
            // ANSI palette convention: indices 0-6 and 8 (dark grey) are dark
            // backgrounds; 7 (light grey) and the bright pairs 9-15 are light.
            return index <= 6 || index == 8;
        }
    }

    true
}

fn action_pair_label(keybindings: &KeyBindings, left: Action, right: Action) -> String {
    format!(
        "{}/{}",
        keybindings.primary_label_for_action(left),
        keybindings.primary_label_for_action(right)
    )
}

/// scry's version tag for the footer: `scry vX.Y.Z (abc1234)` when a git build
/// hash is available, otherwise `scry vX.Y.Z`. The hash comes from the
/// compile-time `SCRY_GIT_DESCRIBE` env var (emitted by `build.rs`); it is the
/// empty string when built outside a git checkout, in which case the parens are
/// omitted.
fn version_tag() -> String {
    let describe = env!("SCRY_GIT_DESCRIBE");
    if describe.is_empty() {
        format!("scry v{}", env!("CARGO_PKG_VERSION"))
    } else {
        format!("scry v{} ({describe})", env!("CARGO_PKG_VERSION"))
    }
}

/// The styled key legend: each binding's key glyph in the brand accent, the
/// `: label` in muted chrome. Returns one styled span sequence; the trailing
/// padding to full width is applied by the caller.
fn styled_key_legend(keybindings: &KeyBindings) -> Vec<Span<'static>> {
    let accent = Style::default().fg(ui_theme().accent);
    let dim = dir_style();
    let entries = [
        (
            action_pair_label(keybindings, Action::PreviousFile, Action::NextFile),
            "file",
        ),
        (
            action_pair_label(keybindings, Action::NextHunk, Action::PreviousHunk),
            "hunk",
        ),
        (
            keybindings.primary_label_for_action(Action::ToggleReviewed),
            "reviewed",
        ),
        (
            keybindings.primary_label_for_action(Action::OpenEditor),
            "open",
        ),
        (keybindings.primary_label_for_action(Action::Help), "help"),
        (keybindings.primary_label_for_action(Action::Quit), "quit"),
    ];
    let mut spans: Vec<Span<'static>> = Vec::with_capacity(entries.len() * 3);
    for (index, (key, label)) in entries.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled("  ".to_string(), dim));
        }
        spans.push(Span::styled(key.clone(), accent));
        spans.push(Span::styled(format!(": {label}"), dim));
    }
    spans
}

/// Clip a styled span sequence to exactly `width` display columns: drop or
/// partially clip spans past the limit, then pad with a trailing space span so
/// the total width is exactly `width`. Preserves each kept span's style.
fn fit_spans_to_width(spans: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    let mut result: Vec<Span<'static>> = Vec::with_capacity(spans.len() + 1);
    let mut used = 0usize;
    for span in spans {
        if used >= width {
            break;
        }
        let span_width = display_width(&span.content);
        if used + span_width <= width {
            used += span_width;
            result.push(span);
        } else {
            let remaining = width - used;
            let clipped = slice_columns(&span.content, 0, remaining);
            used += display_width(&clipped);
            result.push(Span::styled(clipped, span.style));
        }
    }
    if used < width {
        result.push(Span::raw(" ".repeat(width - used)));
    }
    result
}

/// Position and length of a scrollbar thumb over a `track_len`-row track, given
/// how many content rows exist, how many are visible, and the current scroll
/// offset. Returns `None` when the content fits the viewport (no scrollbar).
///
/// The thumb length is proportional to the visible fraction (at least one row),
/// and its start is proportional to the scroll position, with the last scroll
/// position pinned to the track bottom so reaching the end always parks the
/// thumb against the floor.
pub(crate) fn scrollbar_thumb_range(
    track_len: usize,
    total_rows: usize,
    visible_rows: usize,
    scroll_offset: usize,
) -> Option<(usize, usize)> {
    if track_len == 0 || total_rows <= visible_rows || visible_rows == 0 {
        return None;
    }
    // The early return guarantees total_rows > visible_rows, so max_scroll > 0.
    let max_scroll = total_rows - visible_rows;
    let thumb_len = ((visible_rows * track_len) / total_rows).clamp(1, track_len);
    let scroll_span = track_len - thumb_len;
    // Round to nearest so intermediate positions don't bias upward.
    let thumb_start = (scroll_offset * scroll_span + max_scroll / 2) / max_scroll;
    Some((thumb_start.min(scroll_span), thumb_len))
}

/// True when track row `row` falls inside the thumb described by `range`.
fn row_in_thumb(range: Option<(usize, usize)>, row: usize) -> bool {
    match range {
        Some((start, len)) => row >= start && row < start + len,
        None => false,
    }
}

/// Overlay a 1-column scrollbar in the rightmost column of each line of a
/// scrollable region. `lines` are full-width already; this clips each to
/// `width - 1` columns and appends the thumb/track glyph, preserving the
/// exact-width invariant. A no-op when the content fits (`range` is `None`) or
/// the region is too narrow for a track column.
fn overlay_scrollbar(lines: &mut [Line<'static>], width: usize, range: Option<(usize, usize)>) {
    if range.is_none() || width < 2 {
        return;
    }
    let thumb_style = Style::default().fg(ui_theme().accent);
    let track_style = dir_style();
    for (row, line) in lines.iter_mut().enumerate() {
        let spans = std::mem::take(&mut line.spans);
        let mut clipped = fit_spans_to_width(spans, width - 1);
        let (glyph, style) = if row_in_thumb(range, row) {
            (SCROLLBAR_THUMB, thumb_style)
        } else {
            (SCROLLBAR_TRACK, track_style)
        };
        clipped.push(Span::styled(glyph.to_string(), style));
        *line = Line::from(clipped);
    }
}

/// Count, across all files, how many distinct files contain at least one match
/// for `query` and the total number of matching lines. Computed in the render
/// layer so the footer can show "N matches in M files" without depending on the
/// per-current-file search state owned by `AppState`. A line counts once even
/// if the query occurs multiple times on it, matching the per-file match model.
fn search_match_summary(files: &[DiffFileView], matcher: Option<&SearchMatcher>) -> (usize, usize) {
    let Some(matcher) = matcher else {
        return (0, 0);
    };
    let regex = matcher.regex();
    let mut total_lines = 0usize;
    let mut files_with_matches = 0usize;
    for file in files {
        let mut file_hits = 0usize;
        for line in file.right_lines.iter().chain(file.left_lines.iter()) {
            if regex.is_match(line) {
                file_hits += 1;
            }
        }
        if file_hits > 0 {
            files_with_matches += 1;
            total_lines += file_hits;
        }
    }
    (total_lines, files_with_matches)
}

/// Grouped keymap for the help overlay, rendered in place of the diff body.
pub(crate) fn help_lines(keybindings: &KeyBindings, width: usize) -> Vec<Line<'static>> {
    let pair = |left: Action, right: Action| action_pair_label(keybindings, left, right);
    // Single-action rows take their description straight from the action's
    // `ACTIONS` row (the single source of truth); paired rows combine two
    // actions, so their label and joined description stay inline here.
    let one = |action: Action| {
        (
            keybindings.primary_label_for_action(action),
            action.meta().help,
        )
    };

    let groups: Vec<(&str, Vec<(String, &str)>)> = vec![
        (
            "NAVIGATE",
            vec![
                (
                    pair(Action::PreviousFile, Action::NextFile),
                    "previous / next file",
                ),
                (
                    pair(Action::ScrollDown, Action::ScrollUp),
                    "scroll down / up",
                ),
                (pair(Action::PageUp, Action::PageDown), "page up / down"),
                (pair(Action::Top, Action::Bottom), "top / bottom of file"),
                (
                    pair(Action::NextHunk, Action::PreviousHunk),
                    "next / previous hunk",
                ),
                one(Action::GotoFile),
                one(Action::BrowseCommits),
                one(Action::ScopeBack),
            ],
        ),
        (
            "SEARCH",
            vec![
                one(Action::Search),
                (
                    pair(Action::NextMatch, Action::PreviousMatch),
                    "next / previous match",
                ),
            ],
        ),
        (
            "REVIEW",
            vec![
                one(Action::ToggleReviewed),
                one(Action::OpenEditor),
                one(Action::CopyPath),
                one(Action::Refresh),
            ],
        ),
        (
            "VIEW",
            vec![
                one(Action::ToggleView),
                one(Action::ToggleTree),
                one(Action::ToggleOutline),
                one(Action::ToggleFolds),
                one(Action::ExpandFold),
                one(Action::ToggleLog),
                (pair(Action::TreeNarrower, Action::TreeWider), "tree width"),
                (pair(Action::SplitLeft, Action::SplitRight), "pane split"),
                one(Action::Help),
                one(Action::Quit),
            ],
        ),
    ];

    let mut lines = Vec::new();
    lines.push(Line::from(""));
    for (title, entries) in groups {
        lines.push(Line::styled(
            format!("  {title}"),
            Style::default()
                .fg(ui_theme().chrome)
                .add_modifier(Modifier::BOLD),
        ));
        for (key, description) in entries {
            lines.push(Line::from(vec![
                Span::styled(
                    format!("    {key:>9}  "),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::raw(description.to_string()),
            ]));
        }
        lines.push(Line::from(""));
    }
    lines
        .into_iter()
        .map(|line| {
            // Pad to full width so the overlay fully covers the diff.
            let text_width: usize = line
                .spans
                .iter()
                .map(|span| display_width(&span.content))
                .sum();
            let mut spans = line.spans;
            if text_width < width {
                spans.push(Span::raw(" ".repeat(width - text_width)));
            }
            Line::from(spans)
        })
        .collect()
}

/// Full-body overlay listing the commits of the comparison range, newest
/// first, with a selection highlight. Returns exactly `body_line_count` lines.
/// Background tint for the rows inside a marked commit range. A muted dark teal
/// that picks up the accent hue (the left range-bar is the brand accent) so the
/// span reads as one connected, intentionally-selected region — sitting one step
/// below the endpoint's stronger neutral `selected_bg`. Kept local to the
/// overlay so the shared theme stays owned by its lane.
fn commit_range_span_bg() -> Color {
    Color::Rgb(22, 38, 42)
}

fn commit_overlay_lines(
    items: &[CommitListItem],
    selected: usize,
    anchor: Option<usize>,
    width: usize,
    body_line_count: usize,
) -> Vec<Line<'static>> {
    // The inclusive span between the anchor and the highlighted endpoint, when
    // a range anchor is marked. Order-independent so marking either bound first
    // tints the same rows.
    let span = anchor.map(|a| (a.min(selected), a.max(selected)));
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(body_line_count);
    lines.push(Line::from(fit_line("", width)));
    let header = if anchor.is_some() {
        "  COMMITS  (space: clear anchor, enter: review range, esc: clear)"
    } else {
        "  COMMITS  (j/k: move, space: mark range, enter: review, esc: close)"
    };
    lines.push(Line::styled(
        fit_line(header, width),
        Style::default()
            .fg(ui_theme().chrome)
            .add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::from(fit_line("", width)));

    let visible_rows = body_line_count.saturating_sub(3).max(1);
    let scroll = tree_scroll_for_selection(selected, items.len(), visible_rows);
    for (index, item) in items.iter().enumerate().skip(scroll).take(visible_rows) {
        let is_selected = index == selected;
        let is_anchor = anchor == Some(index);
        let in_span = span.is_some_and(|(lo, hi)| (lo..=hi).contains(&index));
        // Endpoint (cursor) gets the \u{25b8} caret; the other range end gets a
        // \u{25c6} diamond, so the two bounds read apart even when far down the
        // list. Rows between just ride the accent bar.
        let marker = if is_selected {
            "\u{25b8} "
        } else if is_anchor {
            "\u{25c6} "
        } else {
            "  "
        };
        let body = match item {
            CommitListItem::Original { label } => format!(" {marker}{label}"),
            CommitListItem::Commit(entry) => format!(
                " {marker}{}  {}  ({})",
                entry.short_sha, entry.subject, entry.relative_time
            ),
        };
        let row_style = if is_selected {
            Style::default()
                .bg(ui_theme().selected_bg)
                .add_modifier(Modifier::BOLD)
        } else if in_span {
            Style::default().bg(commit_range_span_bg())
        } else {
            Style::default()
        };
        // A continuous left-edge accent bar ties the whole span together; rows
        // outside a range get a blank gutter so the columns still line up.
        let (gutter, gutter_style) = if in_span {
            ("\u{258c}", row_style.fg(ui_theme().accent))
        } else {
            (" ", row_style)
        };
        lines.push(Line::from(vec![
            Span::styled(gutter.to_string(), gutter_style),
            Span::styled(fit_line(&body, width.saturating_sub(1)), row_style),
        ]));
    }

    while lines.len() < body_line_count {
        lines.push(Line::from(fit_line("", width)));
    }
    lines.truncate(body_line_count);
    lines
}

/// Render the code-outline overlay: a scrolling, selectable list of the current
/// file's symbols (`kind` label + name), filling the body region exactly so the
/// frame stays the terminal's height. An empty list shows a "no symbols" hint.
fn outline_overlay_lines(
    items: &[OutlineItem],
    selected: usize,
    supported: bool,
    width: usize,
    body_line_count: usize,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(body_line_count);
    lines.push(Line::from(fit_line("", width)));
    lines.push(Line::styled(
        fit_line("  OUTLINE  (j/k: move, enter: jump, esc: close)", width),
        Style::default()
            .fg(ui_theme().chrome)
            .add_modifier(Modifier::BOLD),
    ));
    lines.push(Line::from(fit_line("", width)));

    if items.is_empty() {
        let hint = if supported {
            "  (no symbols found in this file)".to_string()
        } else {
            format!(
                "  outline unavailable for this file type — supported: {}",
                crate::syntree::OUTLINE_LANGUAGES
            )
        };
        lines.push(Line::styled(fit_line(&hint, width), dir_style()));
        while lines.len() < body_line_count {
            lines.push(Line::from(fit_line("", width)));
        }
        lines.truncate(body_line_count);
        return lines;
    }

    let visible_rows = body_line_count.saturating_sub(3).max(1);
    let scroll = tree_scroll_for_selection(selected, items.len(), visible_rows);
    for (index, item) in items.iter().enumerate().skip(scroll).take(visible_rows) {
        let is_selected = index == selected;
        let marker = if is_selected { "\u{25b8} " } else { "  " };
        // Fixed-width kind column keeps the names aligned into a readable table.
        let body = format!(" {marker}{:<6} {}", item.kind.label(), item.name);
        let row_style = if is_selected {
            Style::default()
                .bg(ui_theme().selected_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        lines.push(Line::styled(fit_line(&body, width), row_style));
    }

    while lines.len() < body_line_count {
        lines.push(Line::from(fit_line("", width)));
    }
    lines.truncate(body_line_count);
    lines
}

/// The empty state shown when no files have changed: a brand banner plus, when
/// history is available, a navigable list of recent commits to review.
pub(crate) fn render_empty_state(
    comparison_summary: &str,
    watching: bool,
    refresh_label: &str,
    quit_label: &str,
    commits: Option<(&[CommitListItem], usize)>,
    columns: usize,
    rows: usize,
) -> Vec<Line<'static>> {
    let accent = Style::default().fg(ui_theme().accent);
    let dim = dir_style();
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(rows);

    lines.push(Line::from(fit_line("", columns)));
    lines.push(Line::styled(
        fit_line(
            &format!(
                "  \u{25c9} scry v{} \u{2014} no changed files in {comparison_summary}",
                env!("CARGO_PKG_VERSION")
            ),
            columns,
        ),
        accent.add_modifier(Modifier::BOLD),
    ));
    let hint = if watching {
        format!("  watching for changes\u{2026}     {quit_label}: quit")
    } else {
        format!("  {refresh_label}: refresh     {quit_label}: quit")
    };
    lines.push(Line::styled(fit_line(&hint, columns), dim));
    lines.push(Line::from(fit_line("", columns)));

    if let Some((items, selected)) = commits {
        let remaining = rows.saturating_sub(lines.len()).max(1);
        // The empty-state history list has no range anchor (clean tree).
        lines.extend(commit_overlay_lines(
            items, selected, None, columns, remaining,
        ));
    }

    while lines.len() < rows {
        lines.push(Line::from(fit_line("", columns)));
    }
    lines.truncate(rows);
    lines
}

fn base_style(tint_background: Option<Color>) -> Style {
    let mut style = Style::default();
    if let Some(color) = tint_background {
        style = style.bg(color);
    }
    style
}

/// Where a pane's lines come from for highlight-cache lookups: the cache plus
/// the (file, side) identity and the side's full line list and language.
pub(crate) struct PaneHighlightSource<'a> {
    cache: &'a RefCell<HighlightCache>,
    file_index: usize,
    side: Side,
    language: Option<&'a str>,
    lines: &'a [String],
}

/// Slice cached styled ranges (char coords over the full normalized line) to
/// the visible window `horizontal_offset..+content_width`, then pad to width.
/// The concatenated span text is exactly `pad_to_width(slice_chars(...))`, so
/// downstream emphasis/search coords stay valid.
fn spans_from_styled_ranges(
    full_text: &str,
    styled: &StyledRanges,
    horizontal_offset: usize,
    content_width: usize,
    tint_background: Option<Color>,
) -> Vec<Span<'static>> {
    let chars: Vec<char> = full_text.chars().collect();
    // The offset and width are display COLUMNS (wide chars span two);
    // convert the column window to a char window before slicing the cached
    // char-ranged styles. A wide char straddling the boundary is excluded
    // and covered by the trailing column padding.
    let (window_start, window_end) = column_range_to_char_range(
        full_text,
        horizontal_offset,
        horizontal_offset + content_width,
    );
    let window_start = window_start.min(chars.len());
    let window_end = window_end.min(chars.len()).max(window_start);

    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut cursor = window_start;
    for (style, range) in styled {
        if range.end <= window_start {
            continue;
        }
        if range.start >= window_end {
            break;
        }
        let start = range.start.max(window_start);
        let end = range.end.min(window_end);
        if start > cursor {
            // Defensive: cover any gap between ranges with the base style.
            spans.push(Span::styled(
                chars[cursor..start].iter().collect::<String>(),
                base_style(tint_background),
            ));
        }
        let mut span_style = *style;
        if let Some(color) = tint_background {
            span_style = span_style.bg(color);
        }
        spans.push(Span::styled(
            chars[start..end].iter().collect::<String>(),
            span_style,
        ));
        cursor = end;
    }
    if cursor < window_end {
        spans.push(Span::styled(
            chars[cursor..window_end].iter().collect::<String>(),
            base_style(tint_background),
        ));
    }

    let visible_text: String = chars[window_start..window_end].iter().collect();
    let visible_len = display_width(&visible_text);
    if visible_len < content_width {
        spans.push(Span::styled(
            " ".repeat(content_width - visible_len),
            base_style(tint_background),
        ));
    }
    spans
}

/// Content spans for the visible window of one line: styled ranges from the
/// highlight cache when available, otherwise a single base-styled span.
fn highlighted_window_spans(
    highlight: &PaneHighlightSource<'_>,
    line_index: Option<usize>,
    full_text: &str,
    padded_visible_content: &str,
    horizontal_offset: usize,
    content_width: usize,
    tint_background: Option<Color>,
) -> Vec<Span<'static>> {
    if let Some(index) = line_index {
        let mut cache = highlight.cache.borrow_mut();
        if let Some(styled) = cache.styled_line(
            highlight.file_index,
            highlight.side,
            highlight.language,
            highlight.lines,
            index,
        ) {
            return spans_from_styled_ranges(
                full_text,
                styled,
                horizontal_offset,
                content_width,
                tint_background,
            );
        }
    }
    vec![Span::styled(
        padded_visible_content.to_string(),
        base_style(tint_background),
    )]
}

/// Char ranges (start, end exclusive) of every `query` occurrence in `text`.
/// Deliberately CHAR-indexed, not column-indexed: these ranges are computed
/// against the already-sliced visible window text and consumed by
/// `apply_range_emphasis`, which splits spans of that same text at char
/// offsets — so no column conversion is needed or wanted here.
fn match_ranges(text: &str, matcher: Option<&Regex>) -> Vec<(usize, usize)> {
    let Some(regex) = matcher else {
        return Vec::new();
    };
    regex
        .find_iter(text)
        // Skip empty matches (e.g. `a*` against a gap) — they have no glyphs to
        // emphasise and would otherwise emit zero-width ranges.
        .filter(|m| m.end() > m.start())
        .map(|m| {
            let start = text[..m.start()].chars().count();
            let end = text[..m.end()].chars().count();
            (start, end)
        })
        .collect()
}

/// Split styled spans at range boundaries and patch the style of in-range
/// segments. Ranges are char offsets over the concatenated span text.
///
/// Superseded in the body render path by [`decoration::compose_spans`], which
/// composes the layered decoration model; retained as a focused unit-test
/// oracle for the span-splitting semantics that `compose_spans` reproduces.
#[cfg(test)]
fn apply_range_emphasis(
    spans: Vec<Span<'static>>,
    ranges: &[(usize, usize)],
    patch: impl Fn(Style) -> Style,
) -> Vec<Span<'static>> {
    if ranges.is_empty() {
        return spans;
    }

    let mut result = Vec::with_capacity(spans.len() + ranges.len() * 2);
    let mut offset = 0usize;

    for span in spans {
        let chars: Vec<char> = span.content.chars().collect();
        let span_len = chars.len();
        let span_start = offset;
        let span_end = offset + span_len;
        offset = span_end;

        // Boundaries inside this span from all overlapping ranges.
        let mut cuts: Vec<usize> = vec![0, span_len];
        for (start, end) in ranges {
            if *start > span_start && *start < span_end {
                cuts.push(start - span_start);
            }
            if *end > span_start && *end < span_end {
                cuts.push(end - span_start);
            }
        }
        cuts.sort_unstable();
        cuts.dedup();

        for window in cuts.windows(2) {
            let (from, to) = (window[0], window[1]);
            if from == to {
                continue;
            }
            let absolute_start = span_start + from;
            let in_range = ranges
                .iter()
                .any(|(start, end)| absolute_start >= *start && absolute_start < *end);
            let text: String = chars[from..to].iter().collect();
            let style = if in_range {
                patch(span.style)
            } else {
                span.style
            };
            result.push(Span::styled(text, style));
        }
    }

    result
}

/// Translate a line-emphasis range into a char range over the visible
/// sliced window.
///
/// Coordinate systems, made explicit because they no longer coincide once
/// wide (2-column) characters are involved:
/// - Emphasis ranges arrive as CHAR offsets on the full normalized line
///   (compute_line_emphasis works char-by-char).
/// - `horizontal_offset` and the window produced by `slice_columns` are
///   COLUMN-based.
/// - `apply_range_emphasis` splits spans at CHAR offsets of the window text.
///
/// So: char range on the full line → column range on the full line → shift
/// into the window in column space → back to a char range over the window
/// text. Returns None when nothing of the range is visible.
fn emphasis_char_range_in_window(
    content_text: &str,
    emphasis: (usize, usize),
    horizontal_offset: usize,
    content_width: usize,
    window_text: &str,
) -> Option<(usize, usize)> {
    let (start_col, end_col) = char_range_to_column_range(content_text, emphasis.0, emphasis.1);
    if end_col <= horizontal_offset {
        return None;
    }
    let visible_start_col = start_col.saturating_sub(horizontal_offset);
    let visible_end_col = (end_col - horizontal_offset).min(content_width);
    if visible_end_col <= visible_start_col {
        return None;
    }
    let (start_char, end_char) =
        column_range_to_char_range(window_text, visible_start_col, visible_end_col);
    (end_char > start_char).then_some((start_char, end_char))
}

/// Push base-layer emphasis decorations for a side-by-side pane line. Resolves
/// the emphasis background from the line's change kind, maps each emphasis
/// char-range through the visible window, and adds an emphasis [`Decoration`]
/// for every range that survives clipping.
#[allow(clippy::too_many_arguments)]
fn push_emphasis_decorations(
    set: &mut DecorationSet,
    emphasis: Option<&[(usize, usize)]>,
    line_highlight_kind: LineHighlightKind,
    content_text: &str,
    horizontal_offset: usize,
    content_width: usize,
    window_text: &str,
) {
    let Some(ranges) = emphasis else { return };
    let emphasis_bg = match line_highlight_kind {
        LineHighlightKind::Deleted => ui_theme().diff.del_emphasis,
        LineHighlightKind::Added => ui_theme().diff.add_emphasis,
        LineHighlightKind::None => return,
    };
    push_window_emphasis(
        set,
        ranges,
        emphasis_bg,
        content_text,
        horizontal_offset,
        content_width,
        window_text,
    );
}

/// Map each emphasis char-range (offsets on the full normalized line) through
/// the column-based visible window into window char offsets, and push an
/// emphasis [`Decoration`] painting `background` for every visible range.
fn push_window_emphasis(
    set: &mut DecorationSet,
    ranges: &[(usize, usize)],
    background: Color,
    content_text: &str,
    horizontal_offset: usize,
    content_width: usize,
    window_text: &str,
) {
    for range in ranges {
        if let Some((start, end)) = emphasis_char_range_in_window(
            content_text,
            *range,
            horizontal_offset,
            content_width,
            window_text,
        ) {
            set.push_base(Decoration::emphasis(start, end, background));
        }
    }
}

/// Push override-layer search-match decorations: a highlight [`Decoration`] for
/// every occurrence of `query` in the visible window text.
/// Push search-hit highlights into the override layer. The active `n`/`N` match
/// line gets the brand `accent` background so it stands out from the dimmer
/// `match_bg` used for every other hit.
fn push_search_decorations(
    set: &mut DecorationSet,
    window_text: &str,
    matcher: Option<&Regex>,
    is_current_match: bool,
) {
    let match_fg = ui_theme().search.match_fg;
    let match_bg = if is_current_match {
        ui_theme().accent
    } else {
        ui_theme().search.match_bg
    };
    for (start, end) in match_ranges(window_text, matcher) {
        set.push_override(Decoration::highlight(start, end, match_bg, match_fg));
    }
}

/// The muted gray used for all secondary chrome: rules, footer, fold markers,
/// tree directories, and overlay titles.
fn dir_style() -> Style {
    Style::default().fg(ui_theme().chrome)
}

/// A full-width horizontal rule in the chrome color.
fn horizontal_rule(columns: usize) -> Line<'static> {
    Line::styled("\u{2500}".repeat(columns.max(1)), dir_style())
}

/// Whole-row tint decoration for a line given its change kind and whether it is
/// focused.
///
/// Changed rows use the brighter `*_focused` diff tints when their hunk is
/// focused. Unchanged context rows of the focused hunk get a subtle wash (the
/// selected-row background) so the whole focused hunk — including the context
/// lines that frame it — reads as one block. The result is a [`LineDecoration`]:
/// the row-wide overlay fill consumed as the base background for every cell.
fn tint_for(kind: LineHighlightKind, focused: bool) -> LineDecoration {
    let theme = ui_theme();
    let palette = &theme.diff;
    let background = match (kind, focused) {
        (LineHighlightKind::Deleted, true) => Some(palette.del_bg_focused),
        (LineHighlightKind::Deleted, false) => Some(palette.del_bg),
        (LineHighlightKind::Added, true) => Some(palette.add_bg_focused),
        (LineHighlightKind::Added, false) => Some(palette.add_bg),
        (LineHighlightKind::None, true) => Some(theme.selected_bg),
        (LineHighlightKind::None, false) => None,
    };
    LineDecoration::new(background)
}

/// Inputs for rendering one pane line (the left or right column of one display
/// row). Bundled so the formatters take one argument instead of ten.
#[derive(Clone, Copy)]
struct PaneLineInput<'a> {
    line_value: Option<&'a str>,
    line_index: Option<usize>,
    pane_width: usize,
    line_number_width: usize,
    highlight_kind: LineHighlightKind,
    horizontal_offset: usize,
    highlight: &'a PaneHighlightSource<'a>,
    focused: bool,
    search_matcher: Option<&'a Regex>,
    /// Whether this display row is the active `n`/`N` match — drives the
    /// stronger "current match" highlight versus the dimmer other-match style.
    is_current_match: bool,
    emphasis: Option<&'a [(usize, usize)]>,
}

fn format_pane_line(input: &PaneLineInput<'_>) -> Vec<Span<'static>> {
    let PaneLineInput {
        line_value,
        line_index,
        pane_width,
        line_number_width,
        highlight_kind: line_highlight_kind,
        horizontal_offset,
        highlight,
        focused,
        search_matcher,
        is_current_match,
        emphasis,
    } = *input;
    let line_number_text = match (line_value, line_index) {
        (Some(_), Some(index)) => format!("{:>width$}", index + 1, width = line_number_width),
        _ => " ".repeat(line_number_width),
    };
    let prefix = format!("{line_number_text}\u{2502} ");
    let prefix_width = display_width(&prefix);
    let tint_background = tint_for(line_highlight_kind, focused).background;

    if pane_width <= prefix_width {
        return vec![Span::styled(
            fit_line(&prefix, pane_width),
            base_style(tint_background).fg(ui_theme().gutter),
        )];
    }

    let content_width = pane_width - prefix_width;
    let content_text = line_value.map(normalize_content).unwrap_or_default();
    let visible_content = slice_columns(&content_text, horizontal_offset, content_width);
    let padded_visible_content = pad_to_width(visible_content.clone(), content_width);

    let mut content_spans = highlighted_window_spans(
        highlight,
        line_value.and(line_index),
        &content_text,
        &padded_visible_content,
        horizontal_offset,
        content_width,
        tint_background,
    );
    let mut decorations = DecorationSet::new();
    push_emphasis_decorations(
        &mut decorations,
        emphasis,
        line_highlight_kind,
        &content_text,
        horizontal_offset,
        content_width,
        &padded_visible_content,
    );
    // Match against the UNPADDED window so a greedy/whitespace query (e.g. `\s`,
    // `.*`, `x*`) can't paint the search highlight onto trailing pad cells.
    push_search_decorations(
        &mut decorations,
        &visible_content,
        search_matcher,
        is_current_match,
    );
    decorations.finalize();
    content_spans = compose_spans(content_spans, &decorations);

    let mut spans = vec![Span::styled(
        prefix,
        base_style(tint_background).fg(ui_theme().gutter),
    )];
    spans.extend(content_spans);
    spans
}

fn format_pane_line_noted(input: &PaneLineInput<'_>, noted: bool) -> Vec<Span<'static>> {
    let mut spans = format_pane_line(input);
    if noted && let Some(prefix) = spans.first_mut() {
        let marked = prefix.content.replace('\u{2502}', "\u{258c}");
        *prefix = Span::styled(marked, prefix.style.fg(ui_theme().status.modified));
    }
    spans
}

fn short_commit(commit: &str) -> String {
    commit.chars().take(8).collect()
}

pub(crate) fn get_body_line_count(rows: usize) -> usize {
    rows.saturating_sub(HEADER_LINE_COUNT + FOOTER_LINE_COUNT + FRAME_DIVIDER_LINE_COUNT)
        .max(MIN_BODY_LINE_COUNT)
}

pub(crate) fn create_frame_layout(
    columns: u16,
    rows: u16,
    max_lines: usize,
    split_percent: usize,
) -> FrameLayout {
    let columns = columns as usize;
    let rows = rows as usize;
    let body_line_count = get_body_line_count(rows);
    let available_pane_width = columns.saturating_sub(PANE_SEPARATOR.len()).max(2);
    let split_percent = split_percent.clamp(SPLIT_PERCENT_MIN, SPLIT_PERCENT_MAX);
    let left_pane_width = (available_pane_width * split_percent / 100).max(1);
    let right_pane_width = available_pane_width.saturating_sub(left_pane_width).max(1);
    let line_number_width = max_lines.to_string().len().max(3);
    let left_content_width = left_pane_width.saturating_sub(line_number_width + 1);
    let right_content_width = right_pane_width.saturating_sub(line_number_width + 1);
    let body_start_row = HEADER_LINE_COUNT + 1;
    let body_end_row = body_start_row + body_line_count.saturating_sub(1);
    let left_pane_start_column = 0;
    let left_pane_end_column = left_pane_width.saturating_sub(1);
    let right_pane_start_column = left_pane_width + PANE_SEPARATOR.len();
    let right_pane_end_column = right_pane_start_column + right_pane_width.saturating_sub(1);

    FrameLayout {
        columns,
        tree_width: 0,
        body_line_count,
        separator: PANE_SEPARATOR,
        left_pane_width,
        right_pane_width,
        left_content_width,
        right_content_width,
        line_number_width,
        body_start_row,
        body_end_row,
        left_pane_start_column,
        left_pane_end_column,
        right_pane_start_column,
        right_pane_end_column,
    }
}

/// Number of scrollable body lines for a file in the given view mode.
pub(crate) fn get_visible_line_count(file: &DiffFileView, view_mode: ViewMode) -> usize {
    file.rows_for_mode(view_mode).len()
}

/// Text displayed for a unified row: deletions read from the base file,
/// additions and context from the head file.
pub(crate) fn unified_row_text<'a>(file: &'a DiffFileView, row: &UnifiedRow) -> Option<&'a str> {
    match row.kind {
        UnifiedRowKind::Deleted => row
            .left_index
            .and_then(|index| file.left_lines.get(index))
            .map(String::as_str),
        UnifiedRowKind::Added | UnifiedRowKind::Context | UnifiedRowKind::Changed => row
            .right_index
            .and_then(|index| file.right_lines.get(index))
            .map(String::as_str),
    }
}

pub(crate) fn create_layout_for_mode(
    view_mode: ViewMode,
    columns: u16,
    rows: u16,
    max_lines: usize,
    show_file_tree: bool,
    tree_width: usize,
    split_percent: usize,
) -> FrameLayout {
    // The tree is auto-hidden on narrow terminals where stealing columns
    // would make the diff unreadable.
    let tree_width = if show_file_tree && (columns as usize) >= TREE_MIN_COLUMNS {
        tree_width.clamp(TREE_WIDTH_MIN, TREE_WIDTH_MAX)
    } else {
        0
    };
    let tree_offset = if tree_width > 0 {
        tree_width + display_width(TREE_SEPARATOR)
    } else {
        0
    };
    let body_columns = (columns as usize).saturating_sub(tree_offset) as u16;

    let mut layout = match view_mode {
        ViewMode::SideBySide => create_frame_layout(body_columns, rows, max_lines, split_percent),
        ViewMode::Unified => create_unified_frame_layout(body_columns, rows, max_lines),
    };

    layout.tree_width = tree_width;
    layout.columns = columns as usize;
    layout.left_pane_start_column += tree_offset;
    layout.left_pane_end_column += tree_offset;
    layout.right_pane_start_column += tree_offset;
    layout.right_pane_end_column += tree_offset;
    layout
}

pub(crate) fn create_unified_frame_layout(
    columns: u16,
    rows: u16,
    max_lines: usize,
) -> FrameLayout {
    let columns = (columns as usize).max(2);
    let rows = rows as usize;
    let body_line_count = get_body_line_count(rows);
    let line_number_width = max_lines.to_string().len().max(3);
    // Prefix: old number, space, new number, space, change marker, space.
    let prefix_width = line_number_width * 2 + 3;
    let body_start_row = HEADER_LINE_COUNT + 1;

    FrameLayout {
        columns,
        tree_width: 0,
        body_line_count,
        separator: "",
        left_pane_width: columns,
        right_pane_width: 0,
        left_content_width: columns.saturating_sub(prefix_width),
        right_content_width: 0,
        line_number_width,
        body_start_row,
        body_end_row: body_start_row + body_line_count.saturating_sub(1),
        left_pane_start_column: 0,
        left_pane_end_column: columns.saturating_sub(1),
        right_pane_start_column: columns,
        right_pane_end_column: columns,
    }
}

pub(crate) fn get_max_pane_offsets_for_mode(
    view_mode: ViewMode,
    file: &DiffFileView,
    layout: &FrameLayout,
) -> PaneOffsets {
    match view_mode {
        ViewMode::SideBySide => get_max_pane_offsets(file, layout),
        ViewMode::Unified => PaneOffsets {
            left: get_max_pane_offset(
                file.left_max_content_length
                    .max(file.right_max_content_length),
                layout.left_content_width,
            ),
            right: 0,
        },
    }
}

pub(crate) fn get_pane_for_column_in_mode(
    view_mode: ViewMode,
    column: usize,
    layout: &FrameLayout,
) -> Option<PaneSide> {
    match view_mode {
        ViewMode::SideBySide => get_pane_for_column(column, layout),
        ViewMode::Unified => Some(PaneSide::Left),
    }
}

/// Inputs for rendering one unified-view display row. Bundled to keep the
/// formatter under the argument-count lint.
#[derive(Clone, Copy)]
struct UnifiedLineInput<'a> {
    file: &'a DiffFileView,
    file_index: usize,
    highlight_cache: &'a RefCell<HighlightCache>,
    row: Option<&'a UnifiedRow>,
    layout: &'a FrameLayout,
    horizontal_offset: usize,
    focused: bool,
    search_matcher: Option<&'a Regex>,
    is_current_match: bool,
    noted: bool,
}

fn format_unified_line(input: &UnifiedLineInput<'_>) -> Vec<Span<'static>> {
    let UnifiedLineInput {
        file,
        file_index,
        highlight_cache,
        row,
        layout,
        horizontal_offset,
        focused,
        search_matcher,
        is_current_match,
        noted,
    } = *input;
    let width = layout.line_number_width;
    let (numbers, marker, content, highlight_kind, side, side_line_index) = match row {
        None => (
            format!("{} {}", " ".repeat(width), " ".repeat(width)),
            " ",
            None,
            LineHighlightKind::None,
            Side::Right,
            None,
        ),
        Some(row) => {
            let old_number = row
                .left_index
                .map(|index| format!("{:>width$}", index + 1))
                .unwrap_or_else(|| " ".repeat(width));
            let new_number = row
                .right_index
                .map(|index| format!("{:>width$}", index + 1))
                .unwrap_or_else(|| " ".repeat(width));
            // Deletions read (and highlight) from the base file, additions and
            // context from the head file — mirrors unified_row_text.
            let (marker, highlight_kind, side, side_line_index) = match row.kind {
                UnifiedRowKind::Deleted => {
                    ("-", LineHighlightKind::Deleted, Side::Left, row.left_index)
                }
                UnifiedRowKind::Added => {
                    ("+", LineHighlightKind::Added, Side::Right, row.right_index)
                }
                UnifiedRowKind::Context | UnifiedRowKind::Changed => {
                    (" ", LineHighlightKind::None, Side::Right, row.right_index)
                }
            };
            (
                format!("{old_number} {new_number}"),
                marker,
                unified_row_text(file, row),
                highlight_kind,
                side,
                side_line_index,
            )
        }
    };
    let highlight = match side {
        Side::Left => PaneHighlightSource {
            cache: highlight_cache,
            file_index,
            side,
            language: file.left_language.as_deref(),
            lines: &file.left_lines,
        },
        Side::Right => PaneHighlightSource {
            cache: highlight_cache,
            file_index,
            side,
            language: file.right_language.as_deref(),
            lines: &file.right_lines,
        },
    };

    let numbers = format!("{numbers}\u{2502}");
    let marker_text = format!("{marker} ");
    let prefix = format!("{numbers}{marker_text}");
    let prefix_width = display_width(&prefix);
    let tint_background = tint_for(highlight_kind, focused).background;

    if layout.left_pane_width <= prefix_width {
        return vec![Span::styled(
            fit_line(&prefix, layout.left_pane_width),
            base_style(tint_background),
        )];
    }

    let content_width = layout.left_pane_width - prefix_width;
    let content_text = content.map(normalize_content).unwrap_or_default();
    let visible_content = slice_columns(&content_text, horizontal_offset, content_width);
    let padded_visible_content = pad_to_width(visible_content.clone(), content_width);

    let mut content_spans = highlighted_window_spans(
        &highlight,
        content.and(side_line_index),
        &content_text,
        &padded_visible_content,
        horizontal_offset,
        content_width,
        tint_background,
    );
    let emphasis = row.and_then(|row| match row.kind {
        UnifiedRowKind::Deleted => row
            .left_index
            .and_then(|index| file.left_line_emphasis.get(&index))
            .map(|ranges| (ranges, ui_theme().diff.del_emphasis)),
        UnifiedRowKind::Added => row
            .right_index
            .and_then(|index| file.right_line_emphasis.get(&index))
            .map(|ranges| (ranges, ui_theme().diff.add_emphasis)),
        UnifiedRowKind::Context | UnifiedRowKind::Changed => None,
    });
    let mut decorations = DecorationSet::new();
    if let Some((ranges, bg)) = emphasis {
        push_window_emphasis(
            &mut decorations,
            ranges,
            bg,
            &content_text,
            horizontal_offset,
            content_width,
            &padded_visible_content,
        );
    }
    // Match against the UNPADDED window so a greedy/whitespace query (e.g. `\s`,
    // `.*`, `x*`) can't paint the search highlight onto trailing pad cells.
    push_search_decorations(
        &mut decorations,
        &visible_content,
        search_matcher,
        is_current_match,
    );
    decorations.finalize();
    content_spans = compose_spans(content_spans, &decorations);

    let marker_style = match highlight_kind {
        LineHighlightKind::Deleted => base_style(tint_background).fg(ui_theme().status.deleted),
        LineHighlightKind::Added => base_style(tint_background).fg(ui_theme().status.added),
        LineHighlightKind::None => base_style(tint_background),
    };
    let (numbers, gutter_style) = if noted {
        // Noted line: amber gutter bar replaces the separator.
        (
            numbers.replace('\u{2502}', "\u{258c}"),
            base_style(tint_background).fg(ui_theme().status.modified),
        )
    } else {
        (numbers, base_style(tint_background).fg(ui_theme().gutter))
    };
    let mut spans = vec![
        Span::styled(numbers, gutter_style),
        Span::styled(marker_text, marker_style),
    ];
    spans.extend(content_spans);
    spans
}

fn get_max_pane_offset(max_content_length: usize, content_width: usize) -> usize {
    if content_width == 0 {
        0
    } else {
        max_content_length.saturating_sub(content_width)
    }
}

pub(crate) fn get_max_pane_offsets(file: &DiffFileView, layout: &FrameLayout) -> PaneOffsets {
    PaneOffsets {
        left: get_max_pane_offset(file.left_max_content_length, layout.left_content_width),
        right: get_max_pane_offset(file.right_max_content_length, layout.right_content_width),
    }
}

pub(crate) fn get_pane_for_column(column: usize, layout: &FrameLayout) -> Option<PaneSide> {
    if column >= layout.left_pane_start_column && column <= layout.left_pane_end_column {
        return Some(PaneSide::Left);
    }

    if column >= layout.right_pane_start_column && column <= layout.right_pane_end_column {
        return Some(PaneSide::Right);
    }

    None
}

/// Left-truncate to at most `width` display columns keeping the tail, so
/// deep paths stay recognizable. The result can be one column short of
/// `width` when a wide character would straddle the ellipsis boundary.
fn truncate_keep_tail(value: &str, width: usize) -> String {
    if display_width(value) <= width {
        return value.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let chars: Vec<char> = value.chars().collect();
    let tail_budget = width - 1; // one column for the ellipsis
    let mut tail_width = 0usize;
    let mut start = chars.len();
    while start > 0 {
        let char_width = char_display_width(chars[start - 1]);
        if tail_width + char_width > tail_budget {
            break;
        }
        tail_width += char_width;
        start -= 1;
    }
    let tail: String = chars[start..].iter().collect();
    format!("\u{2026}{tail}")
}

/// Build the file-tree name cell as styled spans, accenting the chars that the
/// go-to-file filter matched.
///
/// `matched` holds char offsets into `name` (the filename tail) to emphasize.
/// The name is left-truncated keeping the tail (mirroring [`truncate_keep_tail`])
/// and right-padded to `name_width`; matched chars that survive truncation get
/// `accent_style`, everything else `base_style`. The combined spans are always
/// exactly `name_width` display columns so the row stays width-exact.
fn accented_name_spans(
    name: &str,
    matched: &HashSet<usize>,
    name_width: usize,
    base_style: Style,
    accent_style: Style,
) -> Vec<Span<'static>> {
    if name_width == 0 {
        return Vec::new();
    }

    let chars: Vec<char> = name.chars().collect();

    // Determine which original filename char indices are displayed, and any
    // leading ellipsis, mirroring `truncate_keep_tail`.
    let (start, leading_ellipsis) = if display_width(name) <= name_width {
        (0usize, false)
    } else {
        let tail_budget = name_width - 1; // one column for the ellipsis
        let mut tail_width = 0usize;
        let mut start = chars.len();
        while start > 0 {
            let char_width = char_display_width(chars[start - 1]);
            if tail_width + char_width > tail_budget {
                break;
            }
            tail_width += char_width;
            start -= 1;
        }
        (start, true)
    };

    // Emit one span per char, coalescing runs of the same style. Matched chars
    // (only those that survived truncation) accent; the ellipsis and padding
    // are never accented.
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut current: Option<(bool, String)> = None;
    let push = |spans: &mut Vec<Span<'static>>, current: &mut Option<(bool, String)>| {
        if let Some((accented, text)) = current.take() {
            let style = if accented { accent_style } else { base_style };
            spans.push(Span::styled(text, style));
        }
    };

    if leading_ellipsis {
        current = Some((false, "\u{2026}".to_string()));
    }

    let mut used_columns = if leading_ellipsis { 1 } else { 0 };
    for (offset, ch) in chars.iter().enumerate().skip(start) {
        let accented = matched.contains(&offset);
        used_columns += char_display_width(*ch);
        match &mut current {
            Some((cur_accent, text)) if *cur_accent == accented => text.push(*ch),
            _ => {
                push(&mut spans, &mut current);
                current = Some((accented, ch.to_string()));
            }
        }
    }
    push(&mut spans, &mut current);

    // Right-pad with spaces (never accented) to keep the cell width-exact.
    if used_columns < name_width {
        spans.push(Span::styled(
            " ".repeat(name_width - used_columns),
            base_style,
        ));
    }

    spans
}

fn status_color(status: char) -> Color {
    let status_colors = ui_theme().status;
    match status {
        'A' => status_colors.added,
        'D' => status_colors.deleted,
        'R' | 'C' => status_colors.renamed,
        _ => status_colors.modified,
    }
}

/// Inputs for rendering one file-tree sidebar cell. Bundled to keep the
/// formatter under the argument-count lint.
#[derive(Clone, Copy)]
struct TreeCellInput<'a> {
    tree_rows: &'a [TreeRow],
    row_index: usize,
    files: &'a [DiffFileView],
    selected_file_index: usize,
    reviewed_flags: &'a [bool],
    changed_since_review: &'a [bool],
    collapsed_dirs: &'a HashSet<String>,
    /// Go-to-file match highlight: file_index → display-path char offsets that
    /// matched the filter. Empty when no filter is active.
    match_indices: &'a HashMap<usize, Vec<u32>>,
    width: usize,
}

fn format_tree_cell(input: &TreeCellInput<'_>) -> Vec<Span<'static>> {
    let TreeCellInput {
        tree_rows,
        row_index,
        files,
        selected_file_index,
        reviewed_flags,
        changed_since_review,
        collapsed_dirs,
        match_indices,
        width,
    } = *input;
    let Some(row) = tree_rows.get(row_index) else {
        return vec![Span::raw(" ".repeat(width))];
    };

    match row {
        TreeRow::Directory { path } => {
            let marker = if collapsed_dirs.contains(path) {
                "\u{25b8} " // collapsed
            } else {
                "\u{25be} " // expanded
            };
            let label_width = width.saturating_sub(2);
            let text = format!(
                "{marker}{}",
                pad_to_width(truncate_keep_tail(path, label_width), label_width)
            );
            vec![Span::styled(text, dir_style())]
        }
        TreeRow::File { file_index } => {
            let file = &files[*file_index];
            let status = file.descriptor.raw_status.chars().next().unwrap_or(' ');
            let reviewed = reviewed_flags.get(*file_index).copied().unwrap_or(false);
            let changed_since = changed_since_review
                .get(*file_index)
                .copied()
                .unwrap_or(false);
            let added = file.right_added_line_indexes.len();
            let deleted = file.left_deleted_line_indexes.len();
            let name = file_name(&file.descriptor.display_path);

            let row_bg = if *file_index == selected_file_index {
                Some(ui_theme().selected_bg)
            } else {
                None
            };
            let style_with_bg = |mut style: Style| {
                if let Some(bg) = row_bg {
                    style = style.bg(bg).add_modifier(Modifier::BOLD);
                }
                style
            };

            // Right-aligned tail: reviewed mark or +adds -dels stats.
            let (tail_text, tail_style) = if reviewed {
                (
                    "\u{2713} ".to_string(),
                    style_with_bg(Style::default().fg(ui_theme().reviewed)),
                )
            } else if changed_since {
                // Reviewed before, edited since — needs another look.
                (
                    format!("\u{0394} +{added} -{deleted} "),
                    style_with_bg(Style::default().fg(ui_theme().status.modified)),
                )
            } else {
                (format!("+{added} -{deleted} "), style_with_bg(dir_style()))
            };
            let tail_width = display_width(&tail_text);

            // Reviewed files dim out so the remaining work stands out.
            let name_style = if reviewed {
                style_with_bg(dir_style())
            } else {
                style_with_bg(Style::default())
            };
            let status_style = if reviewed {
                style_with_bg(dir_style())
            } else {
                style_with_bg(Style::default().fg(status_color(status)))
            };

            let name_width = width.saturating_sub(tail_width + 5);

            // Go-to-file highlight: translate the matched display-path char
            // offsets to filename-tail offsets (matches in the directory portion
            // aren't shown in the name cell, so they drop out).
            let name_start = file.descriptor.display_path.chars().count() - name.chars().count();
            let matched_name_chars: HashSet<usize> = match_indices
                .get(file_index)
                .map(|indices| {
                    indices
                        .iter()
                        .filter_map(|&i| (i as usize).checked_sub(name_start))
                        .collect()
                })
                .unwrap_or_default();

            let name_spans = if matched_name_chars.is_empty() {
                vec![Span::styled(
                    pad_to_width(truncate_keep_tail(name, name_width), name_width),
                    name_style,
                )]
            } else {
                // Reuse the search match colour as the accent for matched chars.
                let accent_style = style_with_bg(Style::default().fg(ui_theme().search.match_fg))
                    .add_modifier(Modifier::BOLD);
                accented_name_spans(
                    name,
                    &matched_name_chars,
                    name_width,
                    name_style,
                    accent_style,
                )
            };

            let mut spans = vec![
                Span::styled("  ".to_string(), style_with_bg(Style::default())),
                Span::styled(status.to_string(), status_style),
                Span::styled(" ".to_string(), style_with_bg(Style::default())),
            ];
            spans.extend(name_spans);
            spans.push(Span::styled(
                " ".to_string(),
                style_with_bg(Style::default()),
            ));
            spans.push(Span::styled(tail_text, tail_style));
            spans
        }
    }
}

/// Everything render_frame needs to draw one frame. A struct rather than a
/// parameter list so adding a feature adds a field, not a 26th argument.
/// Frame inputs that don't live in [`AppState`]: the session-owned comparison,
/// keybindings, highlight cache, the current file's noted lines, the terminal
/// size, and the watch/scope flags. Everything else `render_frame` needs is
/// read directly from `&AppState`.
#[derive(Clone, Copy)]
pub(crate) struct RenderCtx<'a> {
    pub(crate) comparison: &'a ResolvedComparison,
    pub(crate) keybindings: &'a KeyBindings,
    /// Lazy per-(file, side) styled-range cache; owned by the event loop and
    /// invalidated whenever the file views are rebuilt.
    pub(crate) highlight_cache: &'a RefCell<HighlightCache>,
    /// 1-based head-file lines of the current file that carry a note.
    pub(crate) noted_lines: &'a HashSet<LineNumber>,
    pub(crate) columns: u16,
    pub(crate) rows: u16,
    pub(crate) watching: bool,
    /// True when the diff is narrowed to a single commit of the range.
    pub(crate) commit_scoped: bool,
}

/// Per-frame geometry computed once in `render_frame` and shared, by reference,
/// with the header/body/footer renderers so each takes a handful of arguments
/// instead of a dozen.
struct FrameLayoutCtx<'a> {
    layout: &'a FrameLayout,
    display_rows: &'a [BodyRow],
    tree_rows: &'a [TreeRow],
    tree_scroll: usize,
    clamped_scroll_offset: DisplayRow,
    clamped_pane_offsets: PaneOffsets,
    max_pane_offsets: PaneOffsets,
    current_file: &'a DiffFileView,
}

/// Render the scrollable body: one line per visible display row, each a tree
/// cell (when the sidebar is open) plus the unified or side-by-side panes.
fn render_body_rows(
    app: &AppState,
    files: &[DiffFileView],
    ctx: &RenderCtx<'_>,
    frame: &FrameLayoutCtx<'_>,
) -> Vec<Line<'static>> {
    let layout = frame.layout;
    let display_rows = frame.display_rows;
    let tree_rows = frame.tree_rows;
    let tree_scroll = frame.tree_scroll;
    let clamped_scroll_offset = frame.clamped_scroll_offset;
    let clamped_pane_offsets = frame.clamped_pane_offsets;
    let current_file = frame.current_file;
    let file_index = app.file_index;
    let reviewed_flags = app.reviewed_flags();
    let changed_since_review = app.changed_since_review_flags();
    let collapsed_dirs = &app.collapsed_dirs;
    let focused_hunk_lines = app.focused_hunk_lines.as_ref();
    let view_mode = app.prefs.view_mode;
    let search_regex = app.active_search_matcher().map(SearchMatcher::regex);
    // The display-row index of the active n/N match (matches BodyRow::Line
    // values), so the body loop can render it with the stronger highlight.
    let current_match_line = app.current_search_match_line();
    let highlight_cache = ctx.highlight_cache;
    let noted_lines = ctx.noted_lines;

    // Tree scrollbar thumb: rendered into the tree/body separator column, so
    // the sidebar gets a thumb without stealing a content column. `None` when
    // the tree fits the viewport.
    let tree_thumb = scrollbar_thumb_range(
        layout.body_line_count,
        tree_rows.len(),
        layout.body_line_count,
        tree_scroll,
    );
    let tree_thumb_style = Style::default().fg(ui_theme().accent);

    // In go-to-file mode the tree highlights the goto-selected match (so arrow
    // navigation is visible); otherwise it highlights the open file.
    let tree_selected_file_index = app.goto_selected_file_index(files).unwrap_or(file_index);

    // While a go-to-file filter is active, map each matched file to the display-
    // path char offsets nucleo matched, so the tree cell can accent those chars.
    // Empty when no filter is active (the normal grouped tree shows no matches).
    let goto_filter = app.goto_filter();
    let match_indices: HashMap<usize, Vec<u32>> = if goto_filter.is_empty() {
        HashMap::new()
    } else {
        filtered_file_matches(files, goto_filter)
            .into_iter()
            .map(|m| (m.file_index, m.indices))
            .collect()
    };

    let mut body_lines: Vec<Line<'static>> = Vec::with_capacity(layout.body_line_count);
    for row in 0..layout.body_line_count {
        let display_index = clamped_scroll_offset + row;
        let display_index = display_index.get();

        let mut row_spans: Vec<Span<'static>> = Vec::new();
        if layout.tree_width > 0 {
            row_spans.extend(format_tree_cell(&TreeCellInput {
                tree_rows,
                row_index: tree_scroll + row,
                files,
                selected_file_index: tree_selected_file_index,
                reviewed_flags,
                changed_since_review,
                collapsed_dirs,
                match_indices: &match_indices,
                width: layout.tree_width,
            }));
            let (separator_glyph, separator_style) = if row_in_thumb(tree_thumb, row) {
                (SCROLLBAR_THUMB, tree_thumb_style)
            } else {
                (TREE_SEPARATOR, dir_style())
            };
            row_spans.push(Span::styled(separator_glyph.to_string(), separator_style));
        }

        let body_width = layout.columns.saturating_sub(
            layout.tree_width
                + if layout.tree_width > 0 {
                    display_width(TREE_SEPARATOR)
                } else {
                    0
                },
        );
        let line_number = match display_rows.get(display_index) {
            Some(BodyRow::Line(raw)) => *raw,
            Some(BodyRow::Fold { first, hidden }) => {
                let marker = format!(
                    "\u{00b7}\u{00b7}\u{00b7} {hidden} unchanged lines ({}-{}) \u{00b7}\u{00b7}\u{00b7}",
                    first + 1,
                    first + hidden
                );
                let pad = body_width.saturating_sub(display_width(&marker)) / 2;
                row_spans.push(Span::styled(
                    fit_line(&format!("{}{marker}", " ".repeat(pad)), body_width),
                    dir_style(),
                ));
                body_lines.push(Line::from(row_spans));
                continue;
            }
            None => {
                row_spans.push(Span::raw(" ".repeat(body_width)));
                body_lines.push(Line::from(row_spans));
                continue;
            }
        };
        // `line_number` is a raw-line index local to this dense loop; wrap it to
        // compare against the raw-line hunk-focus set and current-match marker.
        let focused = focused_hunk_lines
            .map(|lines| lines.contains(&RawLine::new(line_number)))
            .unwrap_or(false);
        let is_current_match = current_match_line == Some(RawLine::new(line_number));

        if view_mode == ViewMode::Unified {
            let unified_row = current_file.unified_rows.get(line_number);
            let noted = unified_row
                .and_then(|row| row.right_index)
                .is_some_and(|index| noted_lines.contains(&LineNumber::from_row_index(index)));
            row_spans.extend(format_unified_line(&UnifiedLineInput {
                file: current_file,
                file_index,
                highlight_cache,
                row: unified_row,
                layout,
                horizontal_offset: clamped_pane_offsets.left,
                focused,
                search_matcher: search_regex,
                is_current_match,
                noted,
            }));
            body_lines.push(Line::from(row_spans));
            continue;
        }

        // Aligned model: this display row knows which line (if any) each pane
        // shows, so an insertion on one side leaves a blank row on the other
        // instead of letting the panes drift.
        let aligned_row = current_file.aligned_rows.get(line_number);
        let left_index = aligned_row.and_then(|row| row.left_index);
        let right_index = aligned_row.and_then(|row| row.right_index);
        let left_line = left_index
            .and_then(|index| current_file.left_lines.get(index))
            .map(String::as_str);
        let right_line = right_index
            .and_then(|index| current_file.right_lines.get(index))
            .map(String::as_str);
        let row_kind = aligned_row.map(|row| row.kind);
        let left_highlight_kind = match row_kind {
            Some(UnifiedRowKind::Deleted | UnifiedRowKind::Changed) if left_line.is_some() => {
                LineHighlightKind::Deleted
            }
            _ => LineHighlightKind::None,
        };
        let right_highlight_kind = match row_kind {
            Some(UnifiedRowKind::Added | UnifiedRowKind::Changed) if right_line.is_some() => {
                LineHighlightKind::Added
            }
            _ => LineHighlightKind::None,
        };

        let left_highlight = PaneHighlightSource {
            cache: highlight_cache,
            file_index,
            side: Side::Left,
            language: current_file.left_language.as_deref(),
            lines: &current_file.left_lines,
        };
        let right_highlight = PaneHighlightSource {
            cache: highlight_cache,
            file_index,
            side: Side::Right,
            language: current_file.right_language.as_deref(),
            lines: &current_file.right_lines,
        };
        let left_rendered = format_pane_line(&PaneLineInput {
            line_value: left_line,
            line_index: left_index,
            pane_width: layout.left_pane_width,
            line_number_width: layout.line_number_width,
            highlight_kind: left_highlight_kind,
            horizontal_offset: clamped_pane_offsets.left,
            highlight: &left_highlight,
            focused,
            search_matcher: search_regex,
            is_current_match,
            emphasis: left_index
                .and_then(|index| current_file.left_line_emphasis.get(&index))
                .map(Vec::as_slice),
        });
        let noted = right_index
            .is_some_and(|index| noted_lines.contains(&LineNumber::from_row_index(index)));
        let right_rendered = format_pane_line_noted(
            &PaneLineInput {
                line_value: right_line,
                line_index: right_index,
                pane_width: layout.right_pane_width,
                line_number_width: layout.line_number_width,
                highlight_kind: right_highlight_kind,
                horizontal_offset: clamped_pane_offsets.right,
                highlight: &right_highlight,
                focused,
                search_matcher: search_regex,
                is_current_match,
                emphasis: right_index
                    .and_then(|index| current_file.right_line_emphasis.get(&index))
                    .map(Vec::as_slice),
            },
            noted,
        );

        row_spans.reserve(left_rendered.len() + right_rendered.len() + 1);
        row_spans.extend(left_rendered);
        row_spans.push(Span::raw(layout.separator));
        row_spans.extend(right_rendered);
        body_lines.push(Line::from(row_spans));
    }
    body_lines
}

/// The two-line header: the file path plus per-file meta (status, review state,
/// hunk counter), then the comparison-context summary line.
/// Split a display path into (directory-with-trailing-slash, filename) so the
/// directory can be dimmed and the filename emphasized.
fn split_dir_name(path: &str) -> (String, String) {
    match path.rfind('/') {
        Some(index) => (path[..=index].to_string(), path[index + 1..].to_string()),
        None => (String::new(), path.to_string()),
    }
}

fn render_header(
    app: &AppState,
    files: &[DiffFileView],
    ctx: &RenderCtx<'_>,
    frame: &FrameLayoutCtx<'_>,
) -> Vec<Line<'static>> {
    let columns = frame.layout.columns;
    let display_rows = frame.display_rows;
    let clamped_scroll_offset = frame.clamped_scroll_offset;
    let current_file = frame.current_file;
    let comparison = ctx.comparison;
    let commit_scoped = ctx.commit_scoped;
    let watching = ctx.watching;
    let file_index = app.file_index;
    let view_mode = app.prefs.view_mode;
    let reviewed_count = app.reviewed_count();
    let current_file_reviewed = app.is_current_file_reviewed();
    let changed_since_review = app.changed_since_review_flags();

    let accent = Style::default().fg(ui_theme().accent);
    let dim = dir_style();
    let bold = Style::default().add_modifier(Modifier::BOLD);

    // ---- Line 1: ◉ brand + path .......... status cluster ----
    let brand = "\u{25c9} "; // ◉
    let raw_status = current_file.descriptor.raw_status.clone();
    let status_char = raw_status.chars().next().unwrap_or('?');

    let hunk_starts = build_hunk_start_lines(current_file, view_mode);
    let hunk_label = if hunk_starts.is_empty() {
        String::new()
    } else {
        let anchor = raw_line_at(display_rows, clamped_scroll_offset);
        let current_hunk = hunk_starts
            .partition_point(|start| *start <= anchor + 3)
            .max(1);
        format!(
            "  \u{25b8}{}/{}", // ▸
            current_hunk.min(hunk_starts.len()),
            hunk_starts.len()
        )
    };
    let (reviewed_glyph, reviewed_color) = if current_file_reviewed {
        ("\u{25cf}", ui_theme().reviewed) // ●
    } else if changed_since_review
        .get(file_index)
        .copied()
        .unwrap_or(false)
    {
        ("\u{25c6}", ui_theme().status.modified) // ◆
    } else {
        ("\u{25cb}", ui_theme().chrome) // ○
    };
    let counter = format!("  {}/{}", file_index + 1, files.len());

    let cluster = vec![
        Span::styled(
            format!(" {raw_status}"),
            Style::default().fg(status_color(status_char)),
        ),
        Span::raw(" "),
        Span::styled(
            reviewed_glyph.to_string(),
            Style::default().fg(reviewed_color),
        ),
        Span::styled(counter.clone(), dim),
        Span::styled(hunk_label.clone(), dim),
    ];
    let cluster_width = display_width(&format!(
        " {raw_status} {reviewed_glyph}{counter}{hunk_label}"
    ));
    let brand_width = display_width(brand);

    let first: Vec<Span<'static>> = if brand_width + cluster_width >= columns {
        // Degenerate narrow frame: clamp brand + path, drop the cluster.
        vec![Span::styled(
            fit_line(
                &format!("{brand}{}", current_file.descriptor.display_path),
                columns,
            ),
            accent,
        )]
    } else {
        let avail = columns - brand_width - cluster_width;
        let path_text = truncate_keep_tail(&current_file.descriptor.display_path, avail);
        let pad = columns - brand_width - display_width(&path_text) - cluster_width;
        let (dir_part, name_part) = split_dir_name(&path_text);
        let mut spans = vec![Span::styled(
            brand.to_string(),
            accent.add_modifier(Modifier::BOLD),
        )];
        if !dir_part.is_empty() {
            spans.push(Span::styled(dir_part, dim));
        }
        spans.push(Span::styled(name_part, bold));
        spans.push(Span::raw(" ".repeat(pad)));
        spans.extend(cluster);
        spans
    };

    // ---- Line 2: comparison context ----
    let total_added: usize = files
        .iter()
        .map(|file| file.right_added_line_indexes.len())
        .sum();
    let total_deleted: usize = files
        .iter()
        .map(|file| file.left_deleted_line_indexes.len())
        .sum();
    let scope = if commit_scoped {
        "  [commit scope]"
    } else {
        ""
    };
    let watch = if watching { "  \u{25c9} watching" } else { "" };
    let reviewed_seg = format!("  reviewed {reviewed_count}/{}", files.len());
    let side_summary = if comparison.includes_uncommitted {
        format!(
            "   {} ({}) \u{2192} working tree",
            comparison.base_ref,
            short_commit(&comparison.base_commit),
        )
    } else {
        format!(
            "   {} ({}) \u{2192} {} ({})",
            comparison.base_ref,
            short_commit(&comparison.base_commit),
            comparison.head_ref,
            short_commit(&comparison.head_commit),
        )
    };
    let core_plain = format!(
        "{}{}  +{total_added} -{total_deleted}{reviewed_seg}{watch}",
        comparison.summary, scope
    );

    let second: Vec<Span<'static>> = if display_width(&core_plain) >= columns {
        vec![Span::styled(fit_line(&core_plain, columns), dim)]
    } else {
        let reviewed_all = reviewed_count == files.len() && !files.is_empty();
        let mut spans = vec![
            Span::styled(format!("{}{scope}", comparison.summary), accent),
            Span::styled(
                format!("  +{total_added}"),
                Style::default().fg(ui_theme().status.added),
            ),
            Span::styled(
                format!(" -{total_deleted}"),
                Style::default().fg(ui_theme().status.deleted),
            ),
            Span::styled(
                reviewed_seg,
                if reviewed_all {
                    Style::default().fg(ui_theme().reviewed)
                } else {
                    dim
                },
            ),
        ];
        if !watch.is_empty() {
            spans.push(Span::styled(watch.to_string(), accent));
        }
        let mut used = display_width(&core_plain);
        if used + display_width(&side_summary) <= columns {
            spans.push(Span::styled(side_summary.clone(), dim));
            used += display_width(&side_summary);
        }
        if used < columns {
            spans.push(Span::raw(" ".repeat(columns - used)));
        }
        spans
    };

    vec![Line::from(first), Line::from(second)]
}

/// The footer: an optional log panel, a horizontal rule, the key legend, and
/// the scroll/pane-offset/search status line.
fn render_footer(
    app: &AppState,
    files: &[DiffFileView],
    ctx: &RenderCtx<'_>,
    frame: &FrameLayoutCtx<'_>,
    first_visible_line: usize,
    last_visible_line: usize,
) -> Vec<Line<'static>> {
    let layout = frame.layout;
    let display_rows = frame.display_rows;
    let clamped_pane_offsets = frame.clamped_pane_offsets;
    let max_pane_offsets = frame.max_pane_offsets;
    let keybindings = ctx.keybindings;
    let search_status_text = app.search_status_text();
    let search_matcher = app.active_search_matcher();
    let log_entries = if app.prefs.show_log {
        Some(app.log_entries())
    } else {
        None
    };

    let mut lines = Vec::new();
    if let Some(entries) = log_entries {
        lines.push(Line::styled(
            fit_line(
                &format!(
                    "\u{2500}\u{2500} log {}",
                    "\u{2500}".repeat(layout.columns.saturating_sub(8))
                ),
                layout.columns,
            ),
            dir_style(),
        ));
        let visible = crate::app::LOG_PANEL_ROWS - 1;
        let start = entries.len().saturating_sub(visible);
        for index in 0..visible {
            let text = entries.get(start + index).map(String::as_str).unwrap_or("");
            lines.push(Line::styled(fit_line(text, layout.columns), dir_style()));
        }
    }
    lines.push(horizontal_rule(layout.columns));

    // Styled legend: accent keys, dim labels, clipped/padded to the full width
    // so the line obeys the exact-width invariant on narrow terminals.
    let legend_spans = fit_spans_to_width(styled_key_legend(keybindings), layout.columns);
    lines.push(Line::from(legend_spans));

    let mut status_parts = vec![format!(
        "rows {first_visible_line}-{last_visible_line}/{}",
        display_rows.len()
    )];
    if clamped_pane_offsets.left > 0 {
        status_parts.push(format!(
            "xL {}/{}",
            clamped_pane_offsets.left, max_pane_offsets.left
        ));
    }
    if clamped_pane_offsets.right > 0 {
        status_parts.push(format!(
            "xR {}/{}",
            clamped_pane_offsets.right, max_pane_offsets.right
        ));
    }
    if !search_status_text.is_empty() {
        status_parts.push(search_status_text);
    }
    // Cross-file search indicator: "N matches in M files" while a query is
    // applied (input-mode previews already surface through search_status_text).
    if search_matcher.is_some() {
        let (matches, file_count) = search_match_summary(files, search_matcher);
        if matches > 0 {
            status_parts.push(format!(
                "{matches} match{} in {file_count} file{}",
                if matches == 1 { "" } else { "es" },
                if file_count == 1 { "" } else { "s" },
            ));
        }
    }
    // Right-align the version tag; drop it if the status fills the width.
    let left = status_parts.join("  ");
    let version = version_tag();
    let status_line = if display_width(&left) + display_width(&version) < layout.columns {
        let pad = layout.columns - display_width(&left) - display_width(&version);
        format!("{left}{}{version}", " ".repeat(pad))
    } else {
        left
    };
    lines.push(Line::styled(
        fit_line(&status_line, layout.columns),
        dir_style(),
    ));
    lines
}

pub(crate) fn render_frame(
    app: &AppState,
    files: &[DiffFileView],
    ctx: &RenderCtx<'_>,
) -> RenderFrameOutput {
    let keybindings = ctx.keybindings;
    let columns = ctx.columns;
    let rows = ctx.rows;
    let file_index = app.file_index;
    let scroll_offset = app.scroll_offset;
    let pane_offsets = app.current_offsets();
    let view_mode = app.prefs.view_mode;
    let show_file_tree = app.prefs.show_file_tree || app.is_goto_input_mode();
    let tree_filter = app.goto_filter();
    let show_help = app.is_help_visible();
    let commit_overlay = app.commit_overlay_view();
    let commit_anchor = app.commit_overlay_anchor();
    let outline_overlay = app.outline_overlay_view();
    let tree_width = app.prefs.tree_width.get();
    let split_percent = app.prefs.split_percent.get();
    let log_entries = if app.prefs.show_log {
        Some(app.log_entries())
    } else {
        None
    };
    let collapsed_dirs = &app.collapsed_dirs;
    let current_file = &files[file_index];
    let max_lines = get_visible_line_count(current_file, view_mode);
    // Reuse the AppState-memoized rows (the keypress handler just populated the
    // cache for this same key) rather than rebuilding them here.
    let display_rows = app.current_display_rows(files);
    let mut layout = create_layout_for_mode(
        view_mode,
        columns,
        rows,
        max_lines,
        show_file_tree,
        tree_width,
        split_percent,
    );
    let log_rows = if log_entries.is_some() {
        crate::app::LOG_PANEL_ROWS
    } else {
        0
    };
    layout.body_line_count = layout.body_line_count.saturating_sub(log_rows).max(1);
    layout.body_end_row = layout.body_start_row + layout.body_line_count.saturating_sub(1);

    let tree_rows = if layout.tree_width > 0 {
        build_tree_rows_collapsed(files, tree_filter, collapsed_dirs)
    } else {
        Vec::new()
    };
    // The tree carries its own scroll offset (wheel-driven, kept in sync to
    // reveal the selection on keyboard nav), so scrolling the tree never moves
    // the open file. Clamp to the current row count in case it shrank.
    let tree_scroll = if tree_rows.is_empty() {
        0
    } else {
        let max = tree_rows.len().saturating_sub(layout.body_line_count);
        app.tree_scroll().min(max)
    };
    let max_scroll = DisplayRow::new(display_rows.len().saturating_sub(layout.body_line_count));
    let clamped_scroll_offset = scroll_offset.min(max_scroll);
    let max_pane_offsets = get_max_pane_offsets_for_mode(view_mode, current_file, &layout);
    let clamped_pane_offsets = PaneOffsets {
        left: pane_offsets.left.min(max_pane_offsets.left),
        right: pane_offsets.right.min(max_pane_offsets.right),
    };

    let frame_ctx = FrameLayoutCtx {
        layout: &layout,
        display_rows: &display_rows,
        tree_rows: &tree_rows,
        tree_scroll,
        clamped_scroll_offset,
        clamped_pane_offsets,
        max_pane_offsets,
        current_file,
    };
    let mut body_lines = render_body_rows(app, files, ctx, &frame_ctx);
    // Body scrollbar: a 1-column thumb in the rightmost terminal column,
    // proportional to the vertical scroll position over all display rows.
    let body_thumb = scrollbar_thumb_range(
        layout.body_line_count,
        display_rows.len(),
        layout.body_line_count,
        clamped_scroll_offset.get(),
    );
    overlay_scrollbar(&mut body_lines, layout.columns, body_thumb);

    let first_visible_line = if display_rows.is_empty() {
        0
    } else {
        clamped_scroll_offset.get() + 1
    };
    let last_visible_line = if display_rows.is_empty() {
        0
    } else {
        display_rows
            .len()
            .min(clamped_scroll_offset.get() + layout.body_line_count)
    };

    let mut lines = render_header(app, files, ctx, &frame_ctx);
    // Separator between the header and the body/overlay.
    lines.push(horizontal_rule(layout.columns));
    if let Some((items, selected, supported)) = outline_overlay {
        lines.extend(outline_overlay_lines(
            items,
            selected,
            supported,
            layout.columns,
            layout.body_line_count,
        ));
    } else if let Some((items, selected)) = commit_overlay {
        lines.extend(commit_overlay_lines(
            items,
            selected,
            commit_anchor,
            layout.columns,
            layout.body_line_count,
        ));
    } else if show_help {
        let overlay = help_lines(keybindings, layout.columns);
        let visible = layout.body_line_count;
        let total = overlay.len();
        let max_scroll = total.saturating_sub(visible);
        let scroll = app.help_scroll().min(max_scroll);
        let mut shown: Vec<Line<'static>> =
            overlay.into_iter().skip(scroll).take(visible).collect();
        // When the keymap is taller than the viewport, replace the last visible
        // row with a scroll indicator so it's clear there's more (and how).
        if total > visible {
            let indicator = format!(
                "  \u{2191}/\u{2193} scroll  ({}-{}/{})",
                scroll + 1,
                (scroll + visible).min(total),
                total
            );
            shown.pop();
            shown.push(Line::styled(
                fit_line(&indicator, layout.columns),
                dir_style(),
            ));
        }
        while shown.len() < visible {
            shown.push(Line::from(" ".repeat(layout.columns)));
        }
        // Help-overlay scrollbar: thumb over the full keymap height.
        let help_thumb = scrollbar_thumb_range(visible, total, visible, scroll);
        overlay_scrollbar(&mut shown, layout.columns, help_thumb);
        lines.extend(shown);
    } else {
        lines.extend(body_lines);
    }
    lines.extend(render_footer(
        app,
        files,
        ctx,
        &frame_ctx,
        first_visible_line,
        last_visible_line,
    ));

    RenderFrameOutput {
        lines,
        max_scroll,
        clamped_pane_offsets,
    }
}

#[cfg(test)]
mod tests {
    use ratatui::style::{Color, Style};
    use ratatui::text::Span;

    use super::{
        RenderCtx, SCROLLBAR_THUMB, accented_name_spans, apply_range_emphasis,
        emphasis_char_range_in_window, format_pane_line, match_ranges, render_frame,
        scrollbar_thumb_range, search_match_summary, spans_from_styled_ranges, truncate_keep_tail,
        version_tag,
    };
    use crate::app::{AppState, SearchMatcher};
    use crate::config::KeyBindings;
    use crate::git::CommitEntry;
    use crate::highlight::HighlightCache;
    use crate::model::{
        DiffFileDescriptor, DiffFileView, FileContentSource, LineHighlightKind, ResolvedComparison,
        StrategyId, UnifiedRow, UnifiedRowKind, ViewMode,
    };
    use crate::text::display_width;
    use regex::Regex;
    use std::cell::RefCell;
    use std::collections::{HashMap, HashSet};

    fn concatenated(spans: &[Span<'static>]) -> String {
        spans.iter().map(|span| span.content.as_ref()).collect()
    }

    #[test]
    fn styled_range_slicing_clips_to_the_visible_window() {
        let styled = vec![
            (Style::default().fg(Color::Red), 0..4),
            (Style::default().fg(Color::Blue), 4..10),
        ];

        let spans = spans_from_styled_ranges("abcdefghij", &styled, 2, 5, None);

        let texts: Vec<&str> = spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(texts, vec!["cd", "efg"]);
        assert_eq!(spans[0].style.fg, Some(Color::Red));
        assert_eq!(spans[1].style.fg, Some(Color::Blue));
    }

    #[test]
    fn styled_range_slicing_pads_past_end_of_line() {
        let styled = vec![(Style::default().fg(Color::Red), 0..10)];

        let spans = spans_from_styled_ranges("abcdefghij", &styled, 8, 5, None);

        assert_eq!(concatenated(&spans), "ij   ");
        // Offset entirely past the line: pure padding.
        let spans = spans_from_styled_ranges("abcdefghij", &styled, 20, 5, None);
        assert_eq!(concatenated(&spans), "     ");
    }

    #[test]
    fn styled_range_slicing_fills_gaps_and_applies_tint() {
        // Ranges only cover part of the line (e.g. a truncated long line).
        let styled = vec![(Style::default().fg(Color::Red), 0..2)];
        let tint = Some(Color::Rgb(1, 2, 3));

        let spans = spans_from_styled_ranges("abcdef", &styled, 0, 8, tint);

        assert_eq!(concatenated(&spans), "abcdef  ");
        assert!(spans.iter().all(|span| span.style.bg == tint));
        assert_eq!(spans[0].style.fg, Some(Color::Red));
        assert_eq!(spans[1].style.fg, None);
    }

    #[test]
    fn match_ranges_finds_all_occurrences_in_char_coords() {
        let bc = Regex::new("bc").unwrap();
        assert_eq!(match_ranges("abcabc", Some(&bc)), vec![(1, 3), (4, 6)]);
        assert_eq!(match_ranges("abc", None), Vec::<(usize, usize)>::new());
        // Char (not byte) coordinates: the match after a multi-byte prefix.
        let star = Regex::new("star").unwrap();
        assert_eq!(match_ranges("\u{2502} star", Some(&star)), vec![(2, 6)]);
    }

    #[test]
    fn emphasis_splits_spans_at_range_boundaries() {
        let spans = vec![Span::raw("hello world")];
        let patched = apply_range_emphasis(spans, &[(6, 11)], |style| style.bg(Color::Yellow));

        let texts: Vec<&str> = patched.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(texts, vec!["hello ", "world"]);
        assert_eq!(patched[0].style, Style::default());
        assert_eq!(patched[1].style.bg, Some(Color::Yellow));
    }

    #[test]
    fn truncate_keep_tail_counts_columns_not_chars() {
        // ASCII behavior unchanged.
        assert_eq!(truncate_keep_tail("src/deep/path.rs", 8), "\u{2026}path.rs");
        assert_eq!(truncate_keep_tail("short", 8), "short");
        // "日本語ファイル.rs" is 17 columns; budget 8 keeps a 7-column tail.
        assert_eq!(
            truncate_keep_tail("日本語ファイル.rs", 8),
            "\u{2026}イル.rs"
        );
        assert!(display_width(&truncate_keep_tail("日本語ファイル.rs", 8)) <= 8);
    }

    #[test]
    fn pane_line_with_wide_chars_fills_exact_pane_width() {
        use std::cell::RefCell;

        for (line, offset) in [
            ("let x = \"日本語のコメント\";", 0),
            ("let x = \"日本語のコメント\";", 5),
            ("emoji 🦀🦀🦀 line", 7),
            ("plain ascii", 0),
        ] {
            let cache = RefCell::new(crate::highlight::HighlightCache::default());
            let lines = vec![line.to_string()];
            let highlight = super::PaneHighlightSource {
                cache: &cache,
                file_index: 0,
                side: crate::highlight::Side::Right,
                language: None,
                lines: &lines,
            };
            let spans = format_pane_line(&super::PaneLineInput {
                line_value: Some(line),
                line_index: Some(0),
                pane_width: 24,
                line_number_width: 3,
                highlight_kind: LineHighlightKind::None,
                horizontal_offset: offset,
                highlight: &highlight,
                focused: false,
                search_matcher: None,
                is_current_match: false,
                emphasis: None,
            });
            let total: usize = spans.iter().map(|span| display_width(&span.content)).sum();
            assert_eq!(total, 24, "line={line:?} offset={offset}");
        }
    }

    #[test]
    fn emphasis_range_converts_chars_to_window_chars_through_columns() {
        // "ab日cd": columns a=0 b=1 日=2..4 c=4 d=5. Emphasis on char 2 (日).
        let content = "ab日cd";
        let window = crate::text::slice_columns(content, 0, 10);
        assert_eq!(
            emphasis_char_range_in_window(content, (2, 3), 0, 10, &window),
            Some((2, 3))
        );
        // Emphasis on chars 3..5 ("cd") sits at columns 4..6.
        assert_eq!(
            emphasis_char_range_in_window(content, (3, 5), 0, 10, &window),
            Some((3, 5))
        );
        // Scrolled 3 columns: window is " cd" (half of 日 became a space).
        let window = crate::text::slice_columns(content, 3, 10);
        assert_eq!(window, " cd");
        // The 日 emphasis now covers only its visible half: window char 0.
        assert_eq!(
            emphasis_char_range_in_window(content, (2, 3), 3, 10, &window),
            Some((0, 1))
        );
        // "cd" emphasis lands on window chars 1..3.
        assert_eq!(
            emphasis_char_range_in_window(content, (3, 5), 3, 10, &window),
            Some((1, 3))
        );
        // Emphasis scrolled fully out of view yields nothing.
        assert_eq!(
            emphasis_char_range_in_window(content, (0, 1), 3, 10, " cd"),
            None
        );
    }

    #[test]
    fn emphasis_spans_across_span_boundaries() {
        let spans = vec![Span::raw("foo"), Span::raw("bar")];
        let patched = apply_range_emphasis(spans, &[(2, 4)], |style| style.bg(Color::Yellow));

        let texts: Vec<&str> = patched.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(texts, vec!["fo", "o", "b", "ar"]);
        assert_eq!(patched[1].style.bg, Some(Color::Yellow));
        assert_eq!(patched[2].style.bg, Some(Color::Yellow));
        assert_eq!(patched[3].style.bg, None);
    }

    // ---- render_frame snapshot harness ----
    //
    // render_frame has no Frame dependency — it returns a Vec<Line>, so these
    // tests call it directly and snapshot the rendered text grid. The core
    // invariants (frame fills the terminal height; every line is padded to the
    // exact terminal width) catch the layout-math regressions the per-function
    // unit tests above cannot.

    fn test_descriptor(path: &str) -> DiffFileDescriptor {
        DiffFileDescriptor {
            raw_status: "M".to_string(),
            display_path: path.to_string(),
            base_path: Some(path.to_string()),
            head_path: Some(path.to_string()),
            base_source: FileContentSource::Commit,
            head_source: FileContentSource::Commit,
        }
    }

    fn aligned_rows(
        left_len: usize,
        right_len: usize,
        changed: &HashSet<usize>,
    ) -> Vec<UnifiedRow> {
        (0..left_len.max(right_len))
            .map(|index| UnifiedRow {
                kind: if changed.contains(&index) {
                    UnifiedRowKind::Changed
                } else {
                    UnifiedRowKind::Context
                },
                left_index: (index < left_len).then_some(index),
                right_index: (index < right_len).then_some(index),
            })
            .collect()
    }

    fn unified_rows(
        left_len: usize,
        right_len: usize,
        changed: &HashSet<usize>,
    ) -> Vec<UnifiedRow> {
        let mut rows = Vec::new();
        for index in 0..left_len.max(right_len) {
            if changed.contains(&index) {
                if index < left_len {
                    rows.push(UnifiedRow {
                        kind: UnifiedRowKind::Deleted,
                        left_index: Some(index),
                        right_index: None,
                    });
                }
                if index < right_len {
                    rows.push(UnifiedRow {
                        kind: UnifiedRowKind::Added,
                        left_index: None,
                        right_index: Some(index),
                    });
                }
            } else {
                rows.push(UnifiedRow {
                    kind: UnifiedRowKind::Context,
                    left_index: (index < left_len).then_some(index),
                    right_index: (index < right_len).then_some(index),
                });
            }
        }
        rows
    }

    fn snapshot_file(path: &str, left: &[&str], right: &[&str], changed: &[usize]) -> DiffFileView {
        let changed: HashSet<usize> = changed.iter().copied().collect();
        let left_lines: Vec<String> = left.iter().map(|line| line.to_string()).collect();
        let right_lines: Vec<String> = right.iter().map(|line| line.to_string()).collect();
        let left_max = left_lines
            .iter()
            .map(|l| display_width(l))
            .max()
            .unwrap_or(0);
        let right_max = right_lines
            .iter()
            .map(|l| display_width(l))
            .max()
            .unwrap_or(0);
        DiffFileView {
            descriptor: test_descriptor(path),
            review_key: format!("key-{path}"),
            aligned_rows: aligned_rows(left_lines.len(), right_lines.len(), &changed),
            unified_rows: unified_rows(left_lines.len(), right_lines.len(), &changed),
            left_deleted_line_indexes: changed.clone(),
            right_added_line_indexes: changed.clone(),
            left_lines,
            right_lines,
            left_language: None,
            right_language: None,
            left_max_content_length: left_max,
            right_max_content_length: right_max,
            left_line_emphasis: HashMap::new(),
            right_line_emphasis: HashMap::new(),
        }
    }

    fn test_comparison() -> ResolvedComparison {
        ResolvedComparison {
            strategy_id: StrategyId::Range,
            base_ref: "main".to_string(),
            head_ref: "HEAD".to_string(),
            base_commit: "aaaaaaa".to_string(),
            head_commit: "bbbbbbb".to_string(),
            summary: "main..HEAD".to_string(),
            details: Vec::new(),
            ahead_count: None,
            includes_uncommitted: false,
            pathspec: Vec::new(),
        }
    }

    /// Render `app` over `files` at the given terminal size and return the frame
    /// as one string per line (span contents concatenated, styling dropped).
    fn render_grid(app: &AppState, files: &[DiffFileView], columns: u16, rows: u16) -> Vec<String> {
        render_grid_with(app, files, &test_comparison(), false, columns, rows)
    }

    /// Like [`render_grid`] but lets the caller supply the comparison (whose
    /// `summary` the header draws) and the commit-scope flag — the two pieces of
    /// session state a scope-change rebuild swaps in. This is the seam the run
    /// loop's `apply_scope` mutates, so rendering through it proves the new scope
    /// reaches the screen.
    fn render_grid_with(
        app: &AppState,
        files: &[DiffFileView],
        comparison: &ResolvedComparison,
        commit_scoped: bool,
        columns: u16,
        rows: u16,
    ) -> Vec<String> {
        let keybindings = KeyBindings::default();
        let highlight_cache = RefCell::new(HighlightCache::new());
        let noted_lines = HashSet::new();
        let ctx = RenderCtx {
            comparison,
            keybindings: &keybindings,
            highlight_cache: &highlight_cache,
            noted_lines: &noted_lines,
            columns,
            rows,
            watching: false,
            commit_scoped,
        };
        render_frame(app, files, &ctx)
            .lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect()
    }

    /// The two invariants every frame must satisfy: it fills the terminal
    /// height exactly, and every line is padded to the full terminal width.
    fn assert_fills_terminal(grid: &[String], columns: u16, rows: u16) {
        assert_eq!(
            grid.len(),
            rows as usize,
            "frame must produce exactly {rows} lines, got {}",
            grid.len()
        );
        for (index, line) in grid.iter().enumerate() {
            assert_eq!(
                display_width(line),
                columns as usize,
                "line {index} is not padded to width {columns}: {line:?}"
            );
        }
    }

    fn sample_files() -> Vec<DiffFileView> {
        vec![
            snapshot_file(
                "src/alpha.rs",
                &["fn alpha() {", "    old();", "}"],
                &["fn alpha() {", "    new();", "}"],
                &[1],
            ),
            snapshot_file(
                "src/beta.rs",
                &["let x = 1;", "let y = 2;"],
                &["let x = 1;", "let y = 3;"],
                &[1],
            ),
        ]
    }

    #[test]
    fn side_by_side_frame_fills_terminal() {
        let files = sample_files();
        let app = AppState::new(files.len(), vec![false; files.len()], ViewMode::SideBySide);
        let grid = render_grid(&app, &files, 80, 20);
        assert_fills_terminal(&grid, 80, 20);
        // Header carries the path of the current file.
        assert!(grid[0].contains("src/alpha.rs"), "header: {:?}", grid[0]);
    }

    #[test]
    fn unified_frame_fills_terminal() {
        let files = sample_files();
        let app = AppState::new(files.len(), vec![false; files.len()], ViewMode::Unified);
        let grid = render_grid(&app, &files, 80, 20);
        assert_fills_terminal(&grid, 80, 20);
    }

    #[test]
    fn narrow_terminal_still_pads_every_line() {
        let files = sample_files();
        let app = AppState::new(files.len(), vec![false; files.len()], ViewMode::SideBySide);
        // A width that forces header truncation and tight panes.
        let grid = render_grid(&app, &files, 32, 18);
        assert_fills_terminal(&grid, 32, 18);
    }

    #[test]
    fn tree_sidebar_keeps_invariants_and_lists_files() {
        let files = sample_files();
        let mut app = AppState::new(files.len(), vec![false; files.len()], ViewMode::SideBySide);
        app.prefs.show_file_tree = true;
        let grid = render_grid(&app, &files, 100, 20);
        assert_fills_terminal(&grid, 100, 20);
        let joined = grid.join("\n");
        assert!(joined.contains("beta.rs"), "tree should list beta.rs");
    }

    #[test]
    fn folded_unchanged_region_renders_marker() {
        // A long unchanged run so folding produces a collapse marker.
        let lines: Vec<String> = (0..40).map(|i| format!("line {i}")).collect();
        let mut left: Vec<&str> = lines.iter().map(String::as_str).collect();
        let mut right = left.clone();
        left[20] = "changed left";
        right[20] = "changed right";
        let files = vec![snapshot_file("src/big.rs", &left, &right, &[20])];
        let mut app = AppState::new(1, vec![false], ViewMode::SideBySide);
        app.prefs.fold_unchanged = true;
        let grid = render_grid(&app, &files, 80, 24);
        assert_fills_terminal(&grid, 80, 24);
        assert!(
            grid.iter().any(|line| line.contains("unchanged lines")),
            "expected a fold marker"
        );
    }

    #[test]
    fn outline_overlay_replaces_body_and_lists_symbols() {
        let files = sample_files();
        let mut app = AppState::new(files.len(), vec![false; files.len()], ViewMode::SideBySide);
        app.toggle_outline_overlay(&files);
        let grid = render_grid(&app, &files, 80, 20);
        assert_fills_terminal(&grid, 80, 20);
        let joined = grid.join("\n");
        assert!(joined.contains("OUTLINE"), "outline header missing");
        // src/alpha.rs defines `fn alpha`, which the outline lists.
        assert!(joined.contains("alpha"), "outline should list the symbol");
    }

    #[test]
    fn outline_overlay_width_exact_and_distinguishes_empty_states() {
        let items: Vec<crate::syntree::OutlineItem> = Vec::new();
        let width = 100;

        // Supported language, no symbols → "no symbols" hint.
        let supported_lines = super::outline_overlay_lines(&items, 0, true, width, 12);
        // Unsupported file type → an "unavailable" hint that names the languages.
        let unsupported_lines = super::outline_overlay_lines(&items, 0, false, width, 12);

        for lines in [&supported_lines, &unsupported_lines] {
            assert_eq!(lines.len(), 12, "overlay must fill the body region exactly");
            for line in lines.iter() {
                let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                assert_eq!(
                    crate::text::display_width(&text),
                    width,
                    "outline line not width-exact: {line:?}"
                );
            }
        }

        fn joined(lines: &[super::Line<'static>]) -> String {
            lines
                .iter()
                .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref().to_string()))
                .collect()
        }
        assert!(
            joined(&supported_lines).contains("no symbols"),
            "supported-empty hint missing"
        );
        let unsupported = joined(&unsupported_lines);
        assert!(
            unsupported.contains("unavailable") && unsupported.contains("rust"),
            "unsupported hint should explain the file type + list languages"
        );
    }

    #[test]
    fn commit_overlay_replaces_body_and_keeps_invariants() {
        let files = sample_files();
        let mut app = AppState::new(files.len(), vec![false; files.len()], ViewMode::SideBySide);
        app.open_commit_overlay(vec![crate::app::CommitListItem::Commit(CommitEntry {
            short_sha: "abc1234".to_string(),
            subject: "fix the thing".to_string(),
            relative_time: "2 days ago".to_string(),
        })]);
        let grid = render_grid(&app, &files, 80, 20);
        assert_fills_terminal(&grid, 80, 20);
        let joined = grid.join("\n");
        assert!(joined.contains("fix the thing"), "overlay subject missing");
    }

    #[test]
    fn commit_overlay_marks_anchor_and_tints_span_width_exact() {
        let items: Vec<crate::app::CommitListItem> = (0..4)
            .map(|i| {
                crate::app::CommitListItem::Commit(CommitEntry {
                    short_sha: format!("sha{i}"),
                    subject: format!("subject {i}"),
                    relative_time: "now".to_string(),
                })
            })
            .collect();
        // Anchor at row 1, endpoint highlighted at row 3 → span covers 1..=3.
        let width = 60;
        let lines = super::commit_overlay_lines(&items, 3, Some(1), width, 10);

        // Width-exact: every rendered line is exactly `width` display columns.
        for line in &lines {
            let text: String = line
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>();
            assert_eq!(
                crate::text::display_width(&text),
                width,
                "overlay line not width-exact: {line:?}"
            );
        }

        let joined: String = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        // The header advertises the range key once an anchor is set.
        assert!(joined.contains("review range"), "range hint missing");
        // The anchor row carries the diamond, the endpoint the caret, and the
        // span rides a continuous accent left-bar.
        assert!(joined.contains('\u{25c6}'), "anchor diamond missing");
        assert!(joined.contains('\u{25b8}'), "endpoint caret missing");
        assert!(joined.contains('\u{258c}'), "range accent bar missing");
    }

    #[test]
    fn log_panel_keeps_invariants() {
        let files = sample_files();
        let mut app = AppState::new(files.len(), vec![false; files.len()], ViewMode::SideBySide);
        app.prefs.show_log = true;
        app.push_log("first event");
        app.push_log("second event");
        let grid = render_grid(&app, &files, 80, 24);
        assert_fills_terminal(&grid, 80, 24);
        let joined = grid.join("\n");
        assert!(joined.contains("log"), "log panel header missing");
    }

    #[test]
    fn get_max_pane_offset_clamps_and_guards_zero_width() {
        use super::get_max_pane_offset;
        assert_eq!(get_max_pane_offset(100, 40), 60);
        // Content fits the pane — no horizontal scroll.
        assert_eq!(get_max_pane_offset(10, 40), 0);
        // A zero-width content area can never scroll.
        assert_eq!(get_max_pane_offset(100, 0), 0);
    }

    #[test]
    fn get_pane_for_column_maps_boundaries_and_separator_gap() {
        use super::{create_layout_for_mode, get_pane_for_column};
        use crate::model::PaneSide;

        // A wide side-by-side layout: two panes with a separator gap between.
        let layout = create_layout_for_mode(ViewMode::SideBySide, 80, 24, 200, false, 0, 50);
        assert_eq!(
            get_pane_for_column(layout.left_pane_start_column, &layout),
            Some(PaneSide::Left)
        );
        assert_eq!(
            get_pane_for_column(layout.left_pane_end_column, &layout),
            Some(PaneSide::Left)
        );
        assert_eq!(
            get_pane_for_column(layout.right_pane_start_column, &layout),
            Some(PaneSide::Right)
        );
        assert_eq!(
            get_pane_for_column(layout.right_pane_end_column, &layout),
            Some(PaneSide::Right)
        );
        // The gap between the panes belongs to neither.
        if layout.right_pane_start_column > layout.left_pane_end_column + 1 {
            assert_eq!(
                get_pane_for_column(layout.left_pane_end_column + 1, &layout),
                None
            );
        }
        // Past the right edge: neither pane.
        assert_eq!(
            get_pane_for_column(layout.right_pane_end_column + 1, &layout),
            None
        );
    }

    #[test]
    fn search_match_summary_counts_lines_and_distinct_files() {
        let files = vec![
            snapshot_file(
                "src/a.rs",
                &["needle here", "no match"],
                &["needle here", "another needle"],
                &[1],
            ),
            snapshot_file("src/b.rs", &["plain"], &["plain"], &[]),
            snapshot_file("src/c.rs", &["x"], &["has a needle too"], &[0]),
        ];
        // a.rs: right has 2 needle lines + left has 1 = 3; c.rs: 1. b.rs: 0.
        let matcher = SearchMatcher::compile("needle", false, true).unwrap();
        let (matches, file_count) = search_match_summary(&files, Some(&matcher));
        assert_eq!(file_count, 2, "two files contain the query");
        assert_eq!(matches, 4, "four matching lines across both files");
        // No matcher is a no-op.
        assert_eq!(search_match_summary(&files, None), (0, 0));
    }

    #[test]
    fn version_tag_includes_build_hash_or_omits_parens() {
        let tag = version_tag();
        assert!(tag.starts_with("scry v"), "tag: {tag}");
        // When a git hash is present it is shown in parens; otherwise no parens.
        if env!("SCRY_GIT_DESCRIBE").is_empty() {
            assert!(!tag.contains('('), "no parens without a hash: {tag}");
        } else {
            assert!(tag.ends_with(')'), "hash should be parenthesized: {tag}");
            assert!(tag.contains(env!("SCRY_GIT_DESCRIBE")), "tag: {tag}");
        }
    }

    #[test]
    fn scrollbar_thumb_range_handles_fit_top_and_bottom() {
        // Content fits the viewport: no scrollbar.
        assert_eq!(scrollbar_thumb_range(10, 10, 10, 0), None);
        assert_eq!(scrollbar_thumb_range(10, 5, 10, 0), None);
        // 100 rows, 10-row viewport/track. Thumb length ~ visible/total * track.
        let (start, len) = scrollbar_thumb_range(10, 100, 10, 0).expect("scrollable");
        assert_eq!(len, 1, "10/100 of a 10-row track rounds to 1");
        assert_eq!(start, 0, "at the top the thumb sits at row 0");
        // At the bottom (max scroll = 90) the thumb parks against the floor.
        let (start, len) = scrollbar_thumb_range(10, 100, 10, 90).expect("scrollable");
        assert_eq!(start + len, 10, "thumb bottom reaches the track floor");
        // A degenerate zero-width track yields no thumb.
        assert_eq!(scrollbar_thumb_range(0, 100, 10, 0), None);
    }

    #[test]
    fn body_scrollbar_renders_thumb_and_keeps_width() {
        // A file far taller than the viewport forces a scrollbar.
        let lines: Vec<String> = (0..200).map(|i| format!("line {i}")).collect();
        let left: Vec<&str> = lines.iter().map(String::as_str).collect();
        let right = left.clone();
        let files = vec![snapshot_file("src/tall.rs", &left, &right, &[5])];
        let mut app = AppState::new(1, vec![false], ViewMode::SideBySide);
        // Keep every line visible so the content is taller than the viewport
        // and a scrollbar is required.
        app.prefs.fold_unchanged = false;
        let grid = render_grid(&app, &files, 80, 24);
        assert_fills_terminal(&grid, 80, 24);
        // The thumb glyph appears somewhere in the body region.
        assert!(
            grid.iter().any(|line| line.contains(SCROLLBAR_THUMB)),
            "expected a scrollbar thumb glyph in the body"
        );
    }

    #[test]
    fn empty_state_fills_terminal_with_and_without_commits() {
        use super::render_empty_state;
        use crate::git::CommitEntry;

        let to_grid = |lines: Vec<super::Line<'static>>| -> Vec<String> {
            lines
                .iter()
                .map(|line| {
                    line.spans
                        .iter()
                        .map(|span| span.content.as_ref())
                        .collect()
                })
                .collect()
        };

        // No history available: banner only.
        let grid = to_grid(render_empty_state(
            "main..WORKTREE",
            true,
            "R",
            "q",
            None,
            80,
            20,
        ));
        assert_fills_terminal(&grid, 80, 20);
        assert!(grid.iter().any(|l| l.contains("no changed files")));
        assert!(grid.iter().any(|l| l.contains("scry v")));

        // With recent commits: the picker fills the body and the width holds.
        let commits = vec![
            crate::app::CommitListItem::Commit(CommitEntry {
                short_sha: "abc1234".to_string(),
                subject: "do a thing".to_string(),
                relative_time: "1 day ago".to_string(),
            }),
            crate::app::CommitListItem::Commit(CommitEntry {
                short_sha: "def5678".to_string(),
                subject: "do another".to_string(),
                relative_time: "2 days ago".to_string(),
            }),
        ];
        let grid = to_grid(render_empty_state(
            "main..WORKTREE",
            false,
            "R",
            "q",
            Some((&commits, 0)),
            80,
            20,
        ));
        assert_fills_terminal(&grid, 80, 20);
        assert!(grid.iter().any(|l| l.contains("do a thing")));
    }

    // ---- live-update rendering ----
    //
    // These exercise the *apply-then-render* seam the run loop uses: a worker
    // rebuild hands a fresh `Vec<DiffFileView>` to the UI thread, which calls
    // `AppState::rebuilt` (refresh) — the same call `apply_refresh` / `apply_scope`
    // make — and then `render_frame` draws it. Driving the real production
    // rebuild path (`AppState::rebuilt` + `render_frame`) proves the NEW content
    // reaches the screen and stale content does not, while every invariant holds.

    use crate::coords::DisplayRow;

    /// A comparison whose `summary` (drawn in the header) is `summary`, so a
    /// scope-change rebuild's new scope is observable in the rendered frame.
    fn comparison_named(summary: &str) -> ResolvedComparison {
        ResolvedComparison {
            summary: summary.to_string(),
            ..test_comparison()
        }
    }

    /// A file whose `display_path` is `path` and whose right pane carries
    /// `marker` on a changed line, so the body text is unique per build.
    fn marked_file(path: &str, marker: &str) -> DiffFileView {
        snapshot_file(
            path,
            &["context one", "OLD LINE", "context two"],
            &["context one", marker, "context two"],
            &[1],
        )
    }

    // 1. Diff view after a rebuild swaps in a new file set: the frame must show
    //    the NEW file names (tree) and NEW diff body, never the prior content.
    #[test]
    fn rebuild_swaps_diff_view_to_new_content() {
        // Initial build: two files, one body marker.
        let old_files = vec![
            marked_file("src/old_alpha.rs", "WAS_ALPHA"),
            marked_file("src/old_beta.rs", "WAS_BETA"),
        ];
        let mut app = AppState::new(
            old_files.len(),
            vec![false; old_files.len()],
            ViewMode::SideBySide,
        );
        app.prefs.show_file_tree = true;
        let before = render_grid(&app, &old_files, 100, 24).join("\n");
        assert!(
            before.contains("old_alpha.rs"),
            "precondition: old tree entry"
        );
        assert!(
            before.contains("WAS_ALPHA"),
            "precondition: old body marker"
        );

        // A rebuild produces a wholly different file set (new paths + content).
        let new_files = vec![
            marked_file("src/new_gamma.rs", "NOW_GAMMA"),
            marked_file("src/new_delta.rs", "NOW_DELTA"),
            marked_file("src/new_epsilon.rs", "NOW_EPSILON"),
        ];
        // Apply it the way the run loop's `apply_refresh` does: rebuild app state
        // for the new views, carrying the previously-focused path (gone here, so
        // it falls back to the first file).
        let rebuilt = AppState::rebuilt(
            &app,
            &new_files,
            vec![false; new_files.len()],
            Some("src/old_alpha.rs"),
        );

        let grid = render_grid_with(&rebuilt, &new_files, &test_comparison(), false, 100, 24);
        let after = grid.join("\n");

        // Exact-width invariant still holds after the swap.
        assert_fills_terminal(&grid, 100, 24);
        // New tree entries are present; old ones are gone.
        assert!(
            after.contains("new_gamma.rs"),
            "new tree entry missing:\n{after}"
        );
        assert!(after.contains("new_delta.rs"), "new tree entry missing");
        assert!(after.contains("new_epsilon.rs"), "new tree entry missing");
        assert!(!after.contains("old_alpha.rs"), "stale tree entry rendered");
        assert!(!after.contains("old_beta.rs"), "stale tree entry rendered");
        // The new body marker (first file, fallback selection) is shown; the old
        // body marker is not.
        assert!(
            after.contains("NOW_GAMMA"),
            "new body content missing:\n{after}"
        );
        assert!(!after.contains("WAS_ALPHA"), "stale body content rendered");
        assert!(!after.contains("WAS_BETA"), "stale body content rendered");
    }

    // 2a. A rebuild that SHRINKS the content must clamp scroll + file_index so
    //     render shows no past-the-end rows and does not panic.
    #[test]
    fn rebuild_that_shrinks_clamps_scroll_and_selection() {
        // Large initial diff, scrolled deep into the last file.
        let big_lines: Vec<String> = (0..120).map(|i| format!("line {i}")).collect();
        let big_left: Vec<&str> = big_lines.iter().map(String::as_str).collect();
        let mut big_right = big_left.clone();
        big_right[60] = "changed";
        let old_files = [
            snapshot_file("src/a.rs", &big_left, &big_right, &[60]),
            snapshot_file("src/b.rs", &big_left, &big_right, &[60]),
            snapshot_file("src/c.rs", &big_left, &big_right, &[60]),
        ];
        let mut app = AppState::new(
            old_files.len(),
            vec![false; old_files.len()],
            ViewMode::SideBySide,
        );
        app.prefs.fold_unchanged = false;
        app.file_index = 2;
        app.scroll_offset = DisplayRow::new(110);

        // The rebuild collapses to a single tiny file.
        let new_files = vec![snapshot_file("src/tiny.rs", &["x"], &["y"], &[0])];
        // `previous_path` ("src/c.rs") is gone → rebuilt falls back to file 0,
        // and `scroll_to_first_change` re-anchors scroll to a valid row.
        let rebuilt = AppState::rebuilt(&app, &new_files, vec![false], Some("src/c.rs"));
        assert_eq!(rebuilt.file_index, 0, "selection clamped to surviving file");

        // Render must not panic and must respect the invariant.
        let grid = render_grid_with(&rebuilt, &new_files, &test_comparison(), false, 80, 24);
        assert_fills_terminal(&grid, 80, 24);
        let after = grid.join("\n");
        assert!(
            after.contains("tiny.rs"),
            "new file should be shown:\n{after}"
        );
        // The deep scroll into the old 120-line file cannot survive into a
        // 1-line file: render clamps to the top so no blank past-the-end body.
        assert!(
            after.contains('y'),
            "new right-pane content should be visible"
        );
    }

    // 2b. A refresh that keeps the SAME comparison and the same focused path
    //     re-anchors in place: file_index and scroll_offset are preserved.
    #[test]
    fn refresh_same_comparison_reanchors_in_place() {
        let old_files = [
            marked_file("src/keep.rs", "BODY_V1"),
            marked_file("src/other.rs", "OTHER_V1"),
        ];
        let mut app = AppState::new(
            old_files.len(),
            vec![false; old_files.len()],
            ViewMode::SideBySide,
        );
        app.file_index = 1;
        app.scroll_offset = DisplayRow::new(2);

        // A watch refresh rebuilds the same paths with new body content; the
        // focused path ("src/other.rs") survives, so position is carried over.
        let mut new_other = marked_file("src/other.rs", "OTHER_V2");
        new_other.review_key = "key-changed".to_string();
        let new_files = vec![marked_file("src/keep.rs", "BODY_V2"), new_other];
        let rebuilt = AppState::rebuilt(
            &app,
            &new_files,
            vec![false; new_files.len()],
            Some("src/other.rs"),
        );

        // Re-anchor: same file index, same scroll offset carried over.
        assert_eq!(rebuilt.file_index, 1, "focused file index preserved");
        assert_eq!(
            rebuilt.scroll_offset,
            DisplayRow::new(2),
            "scroll offset re-anchored in place"
        );

        // And the refreshed body content renders.
        let grid = render_grid_with(&rebuilt, &new_files, &test_comparison(), false, 100, 24);
        assert_fills_terminal(&grid, 100, 24);
        let after = grid.join("\n");
        assert!(
            after.contains("OTHER_V2"),
            "refreshed body missing:\n{after}"
        );
        assert!(!after.contains("OTHER_V1"), "stale body rendered");
    }

    // 3. Commit-browser scope change: after picking a commit the header reflects
    //    the NEW scope summary (+ [commit scope] tag), the overlay is gone, and
    //    the new scope's body renders.
    #[test]
    fn commit_pick_renders_new_scope_in_header_and_body() {
        let old_files = vec![marked_file("src/range.rs", "RANGE_BODY")];
        let mut app = AppState::new(1, vec![false], ViewMode::SideBySide);

        // Open the commit overlay; it draws the candidate commits over the body.
        app.open_commit_overlay(vec![crate::app::CommitListItem::Commit(CommitEntry {
            short_sha: "deadbee".to_string(),
            subject: "scope me".to_string(),
            relative_time: "1 hour ago".to_string(),
        })]);
        let overlay_summary = "main..HEAD";
        let overlay_grid = render_grid_with(
            &app,
            &old_files,
            &comparison_named(overlay_summary),
            false,
            80,
            20,
        );
        assert_fills_terminal(&overlay_grid, 80, 20);
        let overlay = overlay_grid.join("\n");
        assert!(
            overlay.contains("scope me"),
            "overlay commit subject missing"
        );
        assert!(
            overlay.contains(overlay_summary),
            "header should still show the outgoing scope"
        );

        // Picking a commit re-scopes: the run loop's `apply_scope` rebuilds app
        // state for the new file set (closing the overlay via fresh state) and
        // swaps in the new comparison + commit_scoped flag.
        let scoped_files = vec![marked_file("src/scoped.rs", "SCOPED_BODY")];
        let scoped_app = AppState::rebuilt(&app, &scoped_files, vec![false], None);
        assert!(
            scoped_app.commit_overlay_view().is_none(),
            "rebuilt state drops the overlay"
        );

        let scope_summary = "deadbee^..deadbee";
        let scoped_grid = render_grid_with(
            &scoped_app,
            &scoped_files,
            &comparison_named(scope_summary),
            true,
            80,
            20,
        );
        assert_fills_terminal(&scoped_grid, 80, 20);
        let scoped = scoped_grid.join("\n");
        // Header carries the new scope summary and the commit-scope tag.
        assert!(
            scoped.contains(scope_summary),
            "new scope summary missing:\n{scoped}"
        );
        assert!(
            scoped.contains("[commit scope]"),
            "commit-scope tag missing"
        );
        // Body shows the new scope's file + content, not the old overlay/body.
        assert!(scoped.contains("scoped.rs"), "new scope file missing");
        assert!(scoped.contains("SCOPED_BODY"), "new scope body missing");
        assert!(
            !scoped.contains("scope me"),
            "stale overlay rendered after pick"
        );
        assert!(
            !scoped.contains(overlay_summary),
            "stale scope summary rendered"
        );
    }

    // 4. Stale-input drain (unit-level seam): a rebuild constructs FRESH app
    //    state from the new file set rather than carrying the pre-rebuild
    //    selection/offset when the focused file is gone — so a key queued
    //    against the old view cannot index past the new, smaller file set. The
    //    run loop additionally calls `drain_pending_input` after applying a
    //    rebuild (see coverage note in the report); this asserts the state side.
    #[test]
    fn rebuild_does_not_carry_stale_selection_into_smaller_file_set() {
        // Old view: cursor on the third file, scrolled down.
        let old_files = [
            marked_file("src/x.rs", "X"),
            marked_file("src/y.rs", "Y"),
            marked_file("src/z.rs", "Z"),
        ];
        let mut app = AppState::new(
            old_files.len(),
            vec![false; old_files.len()],
            ViewMode::SideBySide,
        );
        app.file_index = 2;
        app.scroll_offset = DisplayRow::new(50);

        // Rebuild to a single file; the old focused path is gone.
        let new_files = vec![marked_file("src/only.rs", "ONLY")];
        let rebuilt = AppState::rebuilt(&app, &new_files, vec![false], Some("src/z.rs"));

        // The stale index 2 would be out of bounds for a 1-file set; the rebuild
        // resets it to a valid index so any queued key acts on the new state.
        assert!(
            rebuilt.file_index < new_files.len(),
            "file_index must be in bounds for the new file set"
        );
        assert_eq!(rebuilt.file_index, 0);
        // Render proves the in-bounds index is drawable (no panic, invariant ok).
        let grid = render_grid_with(&rebuilt, &new_files, &test_comparison(), false, 80, 20);
        assert_fills_terminal(&grid, 80, 20);
        assert!(grid.join("\n").contains("only.rs"));
    }

    /// For each char position in `name`, the style its rendered span carries —
    /// used to assert exactly which chars the go-to-file highlight accents.
    fn name_char_styles(spans: &[Span<'static>]) -> Vec<(char, Style)> {
        spans
            .iter()
            .flat_map(|span| {
                let style = span.style;
                span.content.chars().map(move |ch| (ch, style))
            })
            .collect()
    }

    #[test]
    fn accented_name_spans_are_width_exact_and_padded() {
        let base = Style::default();
        let accent = Style::default().fg(Color::Yellow);
        let matched: HashSet<usize> = [0, 1].into();

        let spans = accented_name_spans("model.rs", &matched, 20, base, accent);

        // Restyling chars must not change the rendered width — the cell stays
        // exactly `name_width` columns (the *_fills_terminal invariant).
        assert_eq!(display_width(&concatenated(&spans)), 20);
    }

    #[test]
    fn accented_name_spans_highlight_only_matched_chars() {
        let base = Style::default();
        let accent = Style::default().fg(Color::Yellow);
        // Accent the 'm' (0) and the 'd' (2) of "model.rs".
        let matched: HashSet<usize> = [0, 2].into();

        let spans = accented_name_spans("model.rs", &matched, 20, base, accent);
        let styled = name_char_styles(&spans);

        // The first 8 entries are the filename chars; padding follows.
        assert_eq!(styled[0], ('m', accent));
        assert_eq!(styled[1], ('o', base));
        assert_eq!(styled[2], ('d', accent));
        assert_eq!(styled[3], ('e', base));
        // Trailing pad is never accented.
        assert!(
            styled
                .iter()
                .skip(8)
                .all(|(ch, style)| *ch == ' ' && *style == base)
        );
    }

    #[test]
    fn accented_name_spans_drop_matches_lost_to_truncation() {
        let base = Style::default();
        let accent = Style::default().fg(Color::Yellow);
        // Match the very first char of a long name that won't fit; truncation
        // keeps the tail, so that match is dropped (not mis-highlighted).
        let name = "averylongfilename.rs";
        let matched: HashSet<usize> = [0].into();
        let width = 8;

        let spans = accented_name_spans(name, &matched, width, base, accent);
        let rendered = concatenated(&spans);

        assert_eq!(display_width(&rendered), width);
        assert!(
            rendered.starts_with('\u{2026}'),
            "truncated name keeps a tail ellipsis"
        );
        // No char is accented (the only match fell outside the visible tail).
        assert!(
            spans.iter().all(|span| span.style == base),
            "dropped match must not accent any visible char: {spans:?}"
        );
    }
}

//! Pure unicode display-width helpers.
//!
//! Centralises all horizontal text math so wide glyphs (CJK, emoji) occupy the
//! correct number of terminal columns: `display_width`, `slice_columns`, and
//! the char↔column range conversions that map the highlight cache's char-range
//! windows onto column-based pane offsets.
//!
//! ## Grapheme clusters
//!
//! Width and slicing operate on *grapheme clusters* (via `unicode-segmentation`),
//! not raw `char`s, so a base char plus a combining mark (`é` = `e` + `◌́`) or an
//! emoji ZWJ sequence (`👨‍👩‍👧`) is one display unit of the correct width — not N.
//! Each cluster's width is the sum of its chars' `unicode-width`, and `slice_columns`
//! never emits a partial cluster.
//!
//! The char↔column range converters keep operating on `char` *indices* (callers
//! index `chars().collect::<Vec<_>>()` arrays and split styled spans at char
//! offsets), but the per-column math is cluster-aware: a cluster's full width is
//! attributed to its first char and 0 to the trailing combining chars, so column
//! positions line up with what `display_width` reports.
//!
//! ## Configuration (env vars, read once via `LazyLock`)
//!
//! - `SCRY_EAST_ASIAN_WIDTH=1` (also accepts `true`/`yes`/`on`, case-insensitive):
//!   treat East-Asian *Ambiguous* characters as wide (`width_cjk()`), for users on
//!   CJK terminals where those glyphs render double-width. Default: standard
//!   `width()` (ambiguous = 1 column).
//! - `SCRY_TAB_WIDTH=N`: number of columns a tab stop spans (a `\t` advances to the
//!   next multiple of N). Default `8`. Values `<1` fall back to the default.

use std::sync::LazyLock;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Default tab stop width in columns when `SCRY_TAB_WIDTH` is unset/invalid.
const DEFAULT_TAB_WIDTH: usize = 8;

/// Whether East-Asian Ambiguous characters count as wide (2 columns). Resolved
/// once from `SCRY_EAST_ASIAN_WIDTH`; see module docs.
static EAST_ASIAN_WIDTH: LazyLock<bool> = LazyLock::new(|| {
    std::env::var("SCRY_EAST_ASIAN_WIDTH")
        .ok()
        .map(|v| {
            let v = v.trim().to_ascii_lowercase();
            matches!(v.as_str(), "1" | "true" | "yes" | "on")
        })
        .unwrap_or(false)
});

/// Tab-stop width in columns. Resolved once from `SCRY_TAB_WIDTH`; see module docs.
static TAB_WIDTH: LazyLock<usize> = LazyLock::new(|| {
    std::env::var("SCRY_TAB_WIDTH")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n >= 1)
        .unwrap_or(DEFAULT_TAB_WIDTH)
});

fn tab_width() -> usize {
    *TAB_WIDTH
}

/// Width of a single char in columns, honouring the CJK-ambiguous mode. Tabs
/// are *not* handled here (their width depends on the current column) — callers
/// that walk columns special-case `\t` via `advance_col`.
fn raw_char_width(ch: char) -> usize {
    if *EAST_ASIAN_WIDTH {
        UnicodeWidthChar::width_cjk(ch).unwrap_or(0)
    } else {
        UnicodeWidthChar::width(ch).unwrap_or(0)
    }
}

/// Advance a running column position past `ch`, returning the new column.
/// Tabs jump to the next tab stop; everything else adds its char width.
fn advance_col(col: usize, ch: char) -> usize {
    if ch == '\t' {
        let tw = tab_width();
        col + (tw - (col % tw))
    } else {
        col + raw_char_width(ch)
    }
}

/// Display width of one grapheme cluster in columns. The width is the sum of
/// its component chars' widths (combining marks contribute 0). Tabs are handled
/// by the column walkers, not here, so a cluster is never a tab.
fn cluster_width(cluster: &str) -> usize {
    if *EAST_ASIAN_WIDTH {
        UnicodeWidthStr::width_cjk(cluster)
    } else {
        UnicodeWidthStr::width(cluster)
    }
}

/// Terminal display width of `value` in columns. CJK characters and most emoji
/// occupy 2 columns; combining marks fold into their base cluster (0 extra);
/// emoji ZWJ sequences count as a single cluster; tabs expand to the next tab
/// stop. This is the unit all pane/tree/header layout math operates in —
/// distinct from `chars().count()` which only the char-indexed span-splitting
/// code (see render.rs `apply_range_emphasis` / `match_ranges`) should use.
pub(crate) fn display_width(value: &str) -> usize {
    let mut col = 0usize;
    for cluster in value.graphemes(true) {
        if cluster == "\t" {
            col = advance_col(col, '\t');
        } else {
            col += cluster_width(cluster);
        }
    }
    col
}

/// Display width of a single char in columns (0 for combining marks). Honours
/// the CJK-ambiguous mode. Note: this is per-*char*; for cluster-aware width
/// use `display_width` on the whole string.
pub(crate) fn char_display_width(ch: char) -> usize {
    raw_char_width(ch)
}

/// Slice a window of `max_cols` display columns starting at column `start_col`.
///
/// Slicing operates on grapheme clusters: a cluster is emitted whole or not at
/// all (it is never split). When a wide cluster (or tab expansion) straddles the
/// start or end boundary, its visible half is replaced by single spaces so the
/// output width is exact (min of `max_cols` and the columns available past
/// `start_col`).
pub(crate) fn slice_columns(value: &str, start_col: usize, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }

    let end_col = start_col.saturating_add(max_cols);
    let mut result = String::new();
    let mut col = 0usize;

    for cluster in value.graphemes(true) {
        let is_tab = cluster == "\t";
        let cl_start = col;
        let cl_end = if is_tab {
            advance_col(col, '\t')
        } else {
            col + cluster_width(cluster)
        };
        col = cl_end;

        if cl_end <= start_col {
            continue; // entirely before the window
        }
        if cl_start >= end_col {
            break; // entirely after the window
        }
        if is_tab || cl_start < start_col || cl_end > end_col {
            // Straddles a boundary (or is a tab, which has no single glyph):
            // pad the visible portion with spaces.
            let visible = cl_end.min(end_col) - cl_start.max(start_col);
            result.extend(std::iter::repeat_n(' ', visible));
        } else {
            result.push_str(cluster);
        }
    }

    result
}

/// Walk `value`, invoking `f(char_index, col_before, col_after)` for every char.
///
/// Column accounting is grapheme-cluster-aware: a cluster's full width is
/// attributed to its first char (`col_after = col_before + cluster_width`) and
/// 0 to its trailing combining chars (`col_after == col_before`). Tabs advance
/// to the next tab stop. This keeps the char↔column converters operating on char
/// indices (which callers require) while making the column math agree with
/// `display_width`.
///
/// `f` returns `true` to stop early.
fn for_each_char_col(value: &str, mut f: impl FnMut(usize, usize, usize) -> bool) -> usize {
    let mut col = 0usize;
    let mut char_index = 0usize;
    for cluster in value.graphemes(true) {
        if cluster == "\t" {
            let next = advance_col(col, '\t');
            if f(char_index, col, next) {
                return col;
            }
            col = next;
            char_index += 1;
            continue;
        }

        let cl_start = col;
        let cl_end = cl_start + cluster_width(cluster);
        let mut first = true;
        for _ in cluster.chars() {
            let (before, after) = if first {
                (cl_start, cl_end)
            } else {
                (cl_end, cl_end) // trailing combining chars are zero-width
            };
            if f(char_index, before, after) {
                return col;
            }
            char_index += 1;
            first = false;
        }
        col = cl_end;
    }
    col
}

/// Map a char range over `value` to the display-column range it occupies.
///
/// Char indices are preserved (callers pass char-based emphasis ranges); the
/// column math is grapheme-cluster-aware, so a combining mark inside a cluster
/// resolves to the same column as its base char.
pub(crate) fn char_range_to_column_range(
    value: &str,
    start_char: usize,
    end_char: usize,
) -> (usize, usize) {
    let mut start_col = None;
    let mut end_col = None;

    let final_col = for_each_char_col(value, |index, before, _after| {
        if index == start_char {
            start_col = Some(before);
        }
        if index == end_char {
            end_col = Some(before);
            return true;
        }
        false
    });

    let start_col = start_col.unwrap_or(final_col);
    (start_col, end_col.unwrap_or(final_col).max(start_col))
}

/// Map a display-column range over `value` to the char range whose columns
/// intersect it. Inverse of `char_range_to_column_range` for round-tripping
/// emphasis ranges through column space. Returns char indices (callers slice
/// `chars()` arrays), with column math grapheme-cluster-aware.
pub(crate) fn column_range_to_char_range(
    value: &str,
    start_col: usize,
    end_col: usize,
) -> (usize, usize) {
    let mut start_char = None;
    let mut end_char = 0usize;
    let mut char_count = 0usize;

    for_each_char_col(value, |index, ch_start, ch_end| {
        char_count = index + 1;
        let is_continuation = ch_start == ch_end; // zero-width: combining mark
        if ch_end > start_col && ch_start < end_col {
            if start_char.is_none() {
                start_char = Some(index);
            }
            end_char = index + 1;
        } else if is_continuation && start_char.is_some() && end_char == index {
            // A trailing combining char belongs to the cluster whose base we
            // just selected — absorb it so the returned char range slices a
            // whole grapheme cluster, never a base char without its marks.
            end_char = index + 1;
        }
        // Stop once we are fully past the window. A zero-width char at exactly
        // `end_col` (ch_start == ch_end == end_col) is a combining continuation
        // handled above; only break on a positive-width char past the window.
        !is_continuation && ch_start >= end_col && end_col > start_col
    });

    let start_char = start_char.unwrap_or(char_count);
    (start_char, end_char.max(start_char))
}

/// Truncate to at most `width` display columns, appending "..." when content
/// is dropped (and `width` leaves room for it).
pub(crate) fn truncate_to_width(value: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }

    if display_width(value) <= width {
        return value.to_string();
    }

    if width <= 3 {
        return slice_columns(value, 0, width);
    }

    let mut truncated = slice_columns(value, 0, width - 3);
    truncated.push_str("...");
    truncated
}

/// Pad (or hard-slice) `value` to exactly `width` display columns.
pub(crate) fn pad_to_width(value: String, width: usize) -> String {
    let value_width = display_width(&value);
    if value_width > width {
        slice_columns(&value, 0, width)
    } else if value_width == width {
        value
    } else {
        format!("{value}{}", " ".repeat(width - value_width))
    }
}

pub(crate) fn fit_line(value: &str, width: usize) -> String {
    let truncated = truncate_to_width(value, width);
    pad_to_width(truncated, width)
}

pub(crate) fn normalize_content(value: &str) -> String {
    value.replace('\t', "  ").replace('\r', "")
}

/// Widest tab-normalized line in display columns — the horizontal scroll
/// range is measured in columns, not chars.
pub(crate) fn get_max_normalized_line_width(lines: &[String]) -> usize {
    lines
        .iter()
        .map(|line| display_width(&normalize_content(line)))
        .max()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{
        char_range_to_column_range, column_range_to_char_range, display_width, fit_line,
        normalize_content, pad_to_width, slice_columns, truncate_to_width,
    };

    #[test]
    fn display_width_counts_columns_not_chars() {
        assert_eq!(display_width("abc"), 3);
        assert_eq!(display_width("日本語"), 6);
        assert_eq!(display_width("a日b"), 4);
        assert_eq!(display_width("🦀"), 2);
    }

    // --- Grapheme clusters -------------------------------------------------

    #[test]
    fn display_width_folds_combining_marks_into_base() {
        // "é" as base 'e' + combining acute U+0301 is one cluster, width 1
        // (the combining mark contributes 0), even though it is two chars.
        let decomposed = "e\u{0301}";
        assert_eq!(decomposed.chars().count(), 2);
        assert_eq!(display_width(decomposed), 1);
        // A whole word with a combining mark: "café" decomposed = 4 columns.
        let cafe = "cafe\u{0301}";
        assert_eq!(cafe.chars().count(), 5);
        assert_eq!(display_width(cafe), 4);
    }

    #[test]
    fn display_width_counts_zwj_emoji_as_one_cluster() {
        // Family emoji: man + ZWJ + woman + ZWJ + girl — many code points,
        // one grapheme cluster, 2 columns wide.
        let family = "👨\u{200d}👩\u{200d}👧";
        assert!(family.chars().count() > 3);
        assert_eq!(display_width(family), 2);
        // Flag emoji (regional indicators) also collapse to one 2-wide cluster.
        let flag = "🇯🇵";
        assert_eq!(display_width(flag), 2);
    }

    // --- Tabs --------------------------------------------------------------

    #[test]
    fn display_width_expands_tabs_to_tab_stops() {
        // Default tab width 8: a leading tab on an empty line fills to column 8.
        assert_eq!(display_width("\t"), 8);
        // "a\t" → 'a' at col 0, tab jumps to next stop (8).
        assert_eq!(display_width("a\t"), 8);
        assert_eq!(display_width("a\tb"), 9);
        // Already at a tab stop: tab still advances a full stop.
        assert_eq!(display_width("abcdefgh\t"), 16);
        // Two tabs from col 0: 8 then 16.
        assert_eq!(display_width("\t\tx"), 17);
    }

    #[test]
    fn display_width_tabs_interact_with_wide_chars() {
        // 日 = 2 cols → col 2; tab jumps to 8.
        assert_eq!(display_width("日\t"), 8);
        assert_eq!(display_width("日\tx"), 9);
    }

    // --- truncate / fit / pad ---------------------------------------------

    #[test]
    fn truncate_adds_ellipsis_for_long_values() {
        assert_eq!(truncate_to_width("abcdefgh", 6), "abc...");
    }

    #[test]
    fn truncate_counts_wide_chars_as_two_columns() {
        // "日本語" is 6 columns; budget 5 leaves 2 columns before "...".
        assert_eq!(truncate_to_width("日本語", 5), "日...");
        assert_eq!(truncate_to_width("日本語", 6), "日本語");
        // Budget 4 leaves 1 column for content: half of 日 becomes a space.
        assert_eq!(truncate_to_width("日本語x", 4), " ...");
        assert_eq!(display_width(&truncate_to_width("日本語x", 4)), 4);
    }

    #[test]
    fn fit_line_pads_short_values() {
        assert_eq!(fit_line("abc", 5), "abc  ");
    }

    #[test]
    fn fit_line_pads_wide_values_to_exact_columns() {
        assert_eq!(fit_line("日本", 5), "日本 ");
        assert_eq!(display_width(&fit_line("日本語です", 7)), 7);
    }

    #[test]
    fn pad_slices_overlong_wide_values_to_exact_columns() {
        // 6-column string into 3 columns: 日 + half of 本 → space.
        assert_eq!(pad_to_width("日本語".to_string(), 3), "日 ");
        assert_eq!(pad_to_width("日本語".to_string(), 4), "日本");
    }

    #[test]
    fn normalize_content_expands_tabs_and_cr() {
        assert_eq!(normalize_content("a\tb\r"), "a  b");
    }

    // --- slice_columns -----------------------------------------------------

    #[test]
    fn slice_columns_is_charwise_for_ascii() {
        assert_eq!(slice_columns("abcdef", 1, 3), "bcd");
        assert_eq!(slice_columns("abcdef", 0, 99), "abcdef");
        assert_eq!(slice_columns("abcdef", 9, 3), "");
        assert_eq!(slice_columns("abcdef", 1, 0), "");
    }

    #[test]
    fn slice_columns_handles_wide_chars_on_even_boundaries() {
        assert_eq!(slice_columns("日本語", 0, 4), "日本");
        assert_eq!(slice_columns("日本語", 2, 4), "本語");
        assert_eq!(slice_columns("a日b語", 1, 4), "日b ");
    }

    #[test]
    fn slice_columns_replaces_straddling_wide_char_with_space() {
        // Start boundary splits 日: its right half renders as a space.
        assert_eq!(slice_columns("日本語", 1, 4), " 本 ");
        // End boundary splits 本.
        assert_eq!(slice_columns("日本語", 0, 3), "日 ");
        // Both boundaries split wide chars: window covers half of 日 and
        // half of 本 — each visible half is a space.
        assert_eq!(slice_columns("日本語", 1, 2), "  ");
    }

    #[test]
    fn slice_columns_handles_emoji() {
        assert_eq!(slice_columns("a🦀b", 0, 3), "a🦀");
        assert_eq!(slice_columns("a🦀b", 0, 2), "a ");
        assert_eq!(slice_columns("a🦀b", 2, 2), " b");
    }

    #[test]
    fn slice_columns_never_splits_a_grapheme_cluster() {
        // Combining-mark cluster: emit whole or not at all.
        let s = "xe\u{0301}y"; // x, é(=e+combining), y  → 3 columns
        assert_eq!(display_width(s), 3);
        assert_eq!(slice_columns(s, 0, 2), "xe\u{0301}"); // includes the full é
        assert_eq!(slice_columns(s, 1, 1), "e\u{0301}");
        assert_eq!(slice_columns(s, 1, 2), "e\u{0301}y");
        // ZWJ family emoji (2 cols): slicing 1 col of it yields a space, never
        // a partial cluster.
        let fam = "👨\u{200d}👩\u{200d}👧"; // 2 cols
        assert_eq!(
            slice_columns(&format!("a{fam}b"), 1, 2),
            "👨\u{200d}👩\u{200d}👧"
        );
        assert_eq!(slice_columns(&format!("a{fam}b"), 0, 2), "a ");
        // Verify no partial-cluster bytes ever leak: slicing one column of the
        // family yields exactly one space, not a fragment of the cluster.
        let half = slice_columns(&format!("a{fam}b"), 1, 1);
        assert_eq!(half, " ");
    }

    #[test]
    fn slice_columns_expands_tabs() {
        // "a\tb": col 0 = a, tab spans cols 1..8, b at col 8. width 9.
        assert_eq!(display_width("a\tb"), 9);
        // Slice the first 4 columns: 'a' then 3 columns of tab → spaces.
        assert_eq!(slice_columns("a\tb", 0, 4), "a   ");
        // Slice columns 8..9: just 'b'.
        assert_eq!(slice_columns("a\tb", 8, 1), "b");
        // A leading tab sliced to 3 columns → three spaces (never one \t glyph).
        assert_eq!(slice_columns("\tx", 0, 3), "   ");
    }

    #[test]
    fn slice_columns_output_width_is_exact() {
        for start in 0..8 {
            for len in 0..8 {
                let sliced = slice_columns("a日b本c語", start, len);
                let available = display_width("a日b本c語").saturating_sub(start);
                assert_eq!(
                    display_width(&sliced),
                    len.min(available),
                    "start={start} len={len} sliced={sliced:?}"
                );
            }
        }
    }

    #[test]
    fn slice_columns_output_width_is_exact_with_tabs_and_clusters() {
        let s = "a\t日e\u{0301}本"; // mixed: ascii, tab, wide, combining, wide
        let total = display_width(s);
        for start in 0..=total + 1 {
            for len in 0..=total + 1 {
                let sliced = slice_columns(s, start, len);
                let available = total.saturating_sub(start);
                assert_eq!(
                    display_width(&sliced),
                    len.min(available),
                    "start={start} len={len} sliced={sliced:?}"
                );
            }
        }
    }

    // --- char↔column range conversions ------------------------------------

    #[test]
    fn char_range_maps_to_column_range() {
        // "a日b": chars a=0,日=1,b=2; columns a=0,日=1..3,b=3.
        assert_eq!(char_range_to_column_range("a日b", 0, 1), (0, 1));
        assert_eq!(char_range_to_column_range("a日b", 1, 2), (1, 3));
        assert_eq!(char_range_to_column_range("a日b", 0, 3), (0, 4));
        assert_eq!(char_range_to_column_range("abc", 1, 2), (1, 2));
        // Out-of-bounds clamps to the end.
        assert_eq!(char_range_to_column_range("ab", 1, 9), (1, 2));
    }

    #[test]
    fn char_range_handles_combining_marks() {
        // "e\u{0301}b": chars e=0, combining=1, b=2. The combining char shares
        // column 0..1 with its base; b starts at column 1.
        let s = "e\u{0301}b";
        // Range over base + combining (chars 0..2) → columns 0..1.
        assert_eq!(char_range_to_column_range(s, 0, 2), (0, 1));
        // Range over just b (char 2..3) → columns 1..2.
        assert_eq!(char_range_to_column_range(s, 2, 3), (1, 2));
        // Range over just the combining char (1..2) is zero-width at column 1.
        assert_eq!(char_range_to_column_range(s, 1, 2), (1, 1));
    }

    #[test]
    fn char_range_accounts_for_tabs() {
        // "a\tb": chars a=0, \t=1, b=2; columns a=0, tab 1..8, b=8.
        let s = "a\tb";
        assert_eq!(char_range_to_column_range(s, 0, 1), (0, 1));
        assert_eq!(char_range_to_column_range(s, 1, 2), (1, 8));
        assert_eq!(char_range_to_column_range(s, 2, 3), (8, 9));
    }

    #[test]
    fn column_range_maps_back_to_char_range() {
        assert_eq!(column_range_to_char_range("a日b", 0, 1), (0, 1));
        assert_eq!(column_range_to_char_range("a日b", 1, 3), (1, 2));
        // A column range covering half of 日 still selects the whole char.
        assert_eq!(column_range_to_char_range("a日b", 2, 4), (1, 3));
        assert_eq!(column_range_to_char_range("abc", 1, 2), (1, 2));
        // Empty / out-of-range column windows yield empty char ranges.
        assert_eq!(column_range_to_char_range("ab", 2, 2), (2, 2));
        let (start, end) = column_range_to_char_range("ab", 5, 9);
        assert_eq!(start, end);
    }

    #[test]
    fn column_range_includes_combining_chars_with_base() {
        // "e\u{0301}b": column 0..1 is the é cluster — selecting it must pull
        // in BOTH the base char (0) and the combining char (1) so the sliced
        // chars[] array reconstitutes the cluster intact.
        let s = "e\u{0301}b";
        assert_eq!(column_range_to_char_range(s, 0, 1), (0, 2));
        // Column 1..2 is b.
        assert_eq!(column_range_to_char_range(s, 1, 2), (2, 3));
    }

    #[test]
    fn char_column_round_trip_with_clusters_and_tabs() {
        // For each cluster-boundary char range, mapping to columns and back
        // recovers a char range whose sliced text has the same display width.
        let s = "a\t日e\u{0301}b本";
        let chars: Vec<char> = s.chars().collect();
        let n = chars.len();
        for start in 0..=n {
            for end in start..=n {
                let (sc, ec) = char_range_to_column_range(s, start, end);
                if ec == sc {
                    // Empty (zero-column) selections — e.g. a range over only a
                    // combining mark — have no unique char-range inverse; the
                    // column→char map returns an empty range. Skip those.
                    continue;
                }
                let (rs, re) = column_range_to_char_range(s, sc, ec);
                // Round-trip must not lose the selected columns.
                let (rsc, rec) = char_range_to_column_range(s, rs, re);
                assert_eq!(
                    (rsc, rec),
                    (sc, ec),
                    "char {start}..{end} → col {sc}..{ec} → char {rs}..{re}"
                );
            }
        }
    }

    #[test]
    fn max_normalized_line_width_uses_columns() {
        let lines = vec!["abcd".to_string(), "日本語".to_string()];
        assert_eq!(super::get_max_normalized_line_width(&lines), 6);
    }
}

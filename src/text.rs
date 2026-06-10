//! Pure unicode display-width helpers.
//!
//! Centralises all horizontal text math so wide glyphs (CJK, emoji) occupy the
//! correct number of terminal columns: `display_width`, `slice_columns`, and
//! the char↔column range conversions that map the highlight cache's char-range
//! windows onto column-based pane offsets.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Terminal display width of `value` in columns. CJK characters and most
/// emoji occupy 2 columns; combining marks occupy 0. This is the unit all
/// pane/tree/header layout math operates in — distinct from `chars().count()`
/// which only the char-indexed span-splitting code (see render.rs
/// `apply_range_emphasis` / `match_ranges`) should use.
pub(crate) fn display_width(value: &str) -> usize {
    UnicodeWidthStr::width(value)
}

/// Display width of a single char in columns (0 for combining marks).
pub(crate) fn char_display_width(ch: char) -> usize {
    UnicodeWidthChar::width(ch).unwrap_or(0)
}

/// Slice a window of `max_cols` display columns starting at column
/// `start_col`. When a wide character straddles the start or end boundary,
/// its visible half is replaced by a single space so the output width is
/// exact (min of `max_cols` and the columns available past `start_col`).
pub(crate) fn slice_columns(value: &str, start_col: usize, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }

    let end_col = start_col.saturating_add(max_cols);
    let mut result = String::new();
    let mut col = 0usize;

    for ch in value.chars() {
        let width = char_display_width(ch);
        let ch_start = col;
        let ch_end = col + width;
        col = ch_end;

        if ch_end <= start_col {
            continue; // entirely before the window
        }
        if ch_start >= end_col {
            break; // entirely after the window
        }
        if ch_start < start_col || ch_end > end_col {
            // Straddles a boundary: pad the visible half with spaces.
            let visible = ch_end.min(end_col) - ch_start.max(start_col);
            result.extend(std::iter::repeat_n(' ', visible));
        } else {
            result.push(ch);
        }
    }

    result
}

/// Map a char range over `value` to the display-column range it occupies.
pub(crate) fn char_range_to_column_range(
    value: &str,
    start_char: usize,
    end_char: usize,
) -> (usize, usize) {
    let mut col = 0usize;
    let mut start_col = None;
    let mut end_col = None;

    for (index, ch) in value.chars().enumerate() {
        if index == start_char {
            start_col = Some(col);
        }
        if index == end_char {
            end_col = Some(col);
            break;
        }
        col += char_display_width(ch);
    }

    let start_col = start_col.unwrap_or(col);
    (start_col, end_col.unwrap_or(col).max(start_col))
}

/// Map a display-column range over `value` to the char range whose columns
/// intersect it. Inverse of `char_range_to_column_range` for round-tripping
/// emphasis ranges through column space.
pub(crate) fn column_range_to_char_range(
    value: &str,
    start_col: usize,
    end_col: usize,
) -> (usize, usize) {
    let mut col = 0usize;
    let mut start_char = None;
    let mut end_char = 0usize;
    let mut char_count = 0usize;

    for (index, ch) in value.chars().enumerate() {
        char_count = index + 1;
        let width = char_display_width(ch);
        let ch_start = col;
        col += width;
        let ch_end = col;

        if ch_end > start_col && ch_start < end_col {
            if start_char.is_none() {
                start_char = Some(index);
            }
            end_char = index + 1;
        }
        if ch_start >= end_col {
            break;
        }
    }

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
    fn max_normalized_line_width_uses_columns() {
        let lines = vec!["abcd".to_string(), "日本語".to_string()];
        assert_eq!(super::get_max_normalized_line_width(&lines), 6);
    }
}

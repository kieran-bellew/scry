//! Per-file, per-side lazy syntax-highlight cache.
//!
//! `render_frame` used to construct a fresh syntect `HighlightLines` and run a
//! full grammar parse for every visible line on every frame — thousands of
//! parses per second under key-repeat scrolling, and each parse started from a
//! blank state so multi-line constructs (block comments, raw strings)
//! highlighted incorrectly.
//!
//! This cache highlights each full normalized line exactly once, threading the
//! syntect `ParseState`/`HighlightState` from line to line so multi-line
//! constructs carry across. Lines are highlighted as a contiguous prefix:
//! when line N is requested and the prefix only reaches M < N, lines M..=N are
//! highlighted forward from the frontier state. Because every highlighted
//! line's styled ranges are stored, seeking backward is a plain cache hit and
//! only the single frontier state needs to be kept per (file, side).

use std::collections::HashMap;
use std::ops::Range;

use ratatui::style::{Color, Modifier, Style};
use std::sync::LazyLock;
use syntect::{
    highlighting::{FontStyle, HighlightIterator, HighlightState, Highlighter},
    parsing::{ParseState, ScopeStack, SyntaxReference},
};

use crate::{render::THEME, syntax::syntax_set, text::normalize_content};

/// Lines longer than this (in bytes) are truncated before parsing. Grammar
/// parses are super-linear on pathological lines (minified bundles); anything
/// past the cap renders unstyled. The truncated prefix still feeds the parser
/// so line-to-line state stays plausible.
const MAX_HIGHLIGHT_LINE_BYTES: usize = 4096;

/// Theme-derived highlighter, built once: `Highlighter::new` re-parses theme
/// scope selectors, which is wasteful per line.
static HIGHLIGHTER: LazyLock<Highlighter<'static>> = LazyLock::new(|| Highlighter::new(&THEME));

/// Which version of the file a cached line belongs to.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Side {
    Left,
    Right,
}

/// Styled char ranges over the FULL normalized line (not a visible window).
pub(crate) type StyledRanges = Vec<(Style, Range<usize>)>;

fn syntax_for_language(language: &str) -> Option<&'static SyntaxReference> {
    let syntaxes = syntax_set();

    syntaxes
        .find_syntax_by_name(language)
        .or_else(|| syntaxes.find_syntax_by_token(language))
        .or_else(|| syntaxes.find_syntax_by_extension(language))
}

/// Map a syntect style to a ratatui style (foreground + modifiers only; the
/// renderer applies per-line background tints on top). The foreground is routed
/// through [`crate::render::adjust_color`] so the `NO_COLOR` and 256-color
/// fallbacks apply to syntax highlighting exactly as they do to the UI theme.
fn syntect_style_to_ratatui(style: syntect::highlighting::Style) -> Style {
    let foreground = crate::render::adjust_color(Color::Rgb(
        style.foreground.r,
        style.foreground.g,
        style.foreground.b,
    ));
    let mut mapped = Style::default().fg(foreground);

    if style.font_style.contains(FontStyle::BOLD) {
        mapped = mapped.add_modifier(Modifier::BOLD);
    }
    if style.font_style.contains(FontStyle::ITALIC) {
        mapped = mapped.add_modifier(Modifier::ITALIC);
    }
    if style.font_style.contains(FontStyle::UNDERLINE) {
        mapped = mapped.add_modifier(Modifier::UNDERLINED);
    }

    mapped
}

/// Highlight progress for one (file, side): styled output for the contiguous
/// prefix of lines highlighted so far, plus the parser/highlighter state at
/// the frontier so the next line continues where the previous one left off.
struct SideEntry {
    styled: Vec<StyledRanges>,
    parse_state: ParseState,
    highlight_state: HighlightState,
    /// Set when syntect errors on a line; the side stops highlighting rather
    /// than continuing from a corrupt state.
    failed: bool,
}

impl SideEntry {
    fn new(syntax: &SyntaxReference, highlighter: &Highlighter<'_>) -> Self {
        Self {
            styled: Vec::new(),
            parse_state: ParseState::new(syntax),
            highlight_state: HighlightState::new(highlighter, ScopeStack::new()),
            failed: false,
        }
    }

    /// Highlight lines forward until `line_index` is covered.
    fn fill_to(&mut self, lines: &[String], line_index: usize, highlighter: &Highlighter<'_>) {
        let syntaxes = syntax_set();
        while self.styled.len() <= line_index && !self.failed {
            let normalized = normalize_content(&lines[self.styled.len()]);
            let parse_input = truncate_at_char_boundary(&normalized, MAX_HIGHLIGHT_LINE_BYTES);
            // The syntax set is newline-aware; parse with the newline present
            // so end-of-line scopes resolve, then drop it from the ranges.
            let with_newline = format!("{parse_input}\n");

            let Ok(ops) = self.parse_state.parse_line(&with_newline, syntaxes) else {
                self.failed = true;
                return;
            };

            let mut ranges: StyledRanges = Vec::new();
            let mut cursor = 0usize;
            let iterator =
                HighlightIterator::new(&mut self.highlight_state, &ops, &with_newline, highlighter);
            for (style, text) in iterator {
                let char_count = text.chars().count();
                if char_count == 0 {
                    continue;
                }
                ranges.push((syntect_style_to_ratatui(style), cursor..cursor + char_count));
                cursor += char_count;
            }

            // Trim the synthetic trailing newline char out of the ranges.
            let content_chars = with_newline.chars().count() - 1;
            while let Some(last) = ranges.last_mut() {
                if last.1.start >= content_chars {
                    ranges.pop();
                } else {
                    last.1.end = last.1.end.min(content_chars);
                    break;
                }
            }

            self.styled.push(ranges);
        }
    }
}

fn truncate_at_char_boundary(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

enum CacheSlot {
    /// No syntax resolved for the language; nothing to highlight.
    Disabled,
    Active(SideEntry),
}

/// Lazy highlight cache keyed by (file index, side). Owned by the event loop
/// and invalidated wholesale whenever the file views are rebuilt — files are
/// identified by index, so any rebuild can reshuffle every key.
#[derive(Default)]
pub(crate) struct HighlightCache {
    entries: HashMap<(usize, Side), CacheSlot>,
}

impl HighlightCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Drop everything; called when the diff is rebuilt.
    pub(crate) fn invalidate(&mut self) {
        self.entries.clear();
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Styled char ranges over the full normalized line, or `None` when the
    /// line cannot be highlighted (no language, unknown syntax, parse error).
    /// Highlights forward from the last cached state when needed.
    pub(crate) fn styled_line(
        &mut self,
        file_index: usize,
        side: Side,
        language: Option<&str>,
        lines: &[String],
        line_index: usize,
    ) -> Option<&StyledRanges> {
        if line_index >= lines.len() {
            return None;
        }

        let highlighter = &*HIGHLIGHTER;
        let slot = self.entries.entry((file_index, side)).or_insert_with(|| {
            match language.and_then(syntax_for_language) {
                Some(syntax) => CacheSlot::Active(SideEntry::new(syntax, highlighter)),
                None => CacheSlot::Disabled,
            }
        });
        let CacheSlot::Active(entry) = slot else {
            return None;
        };

        entry.fill_to(lines, line_index, highlighter);
        entry.styled.get(line_index)
    }
}

#[cfg(test)]
mod tests {
    use super::{HighlightCache, Side};

    fn lines(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn block_comment_interior_inherits_comment_style() {
        let mut cache = HighlightCache::new();
        let source = lines(&["/*", "inside the comment", "*/", "let value = 1;"]);

        let comment_style = cache
            .styled_line(0, Side::Right, Some("rs"), &source, 0)
            .expect("rust should highlight")[0]
            .0;
        let interior = cache
            .styled_line(0, Side::Right, Some("rs"), &source, 1)
            .expect("interior line should be cached")
            .clone();
        let code_style = cache
            .styled_line(0, Side::Right, Some("rs"), &source, 3)
            .expect("code line should highlight")[0]
            .0;

        // Continuity: the interior of the block comment is styled like the
        // comment opener, not like ordinary identifiers.
        assert_eq!(interior[0].0.fg, comment_style.fg);
        // And code after the comment closes is styled differently again.
        assert_ne!(code_style.fg, comment_style.fg);
    }

    #[test]
    fn styled_ranges_cover_the_full_normalized_line() {
        let mut cache = HighlightCache::new();
        let source = lines(&["let answer = 42;\t// tab"]);

        let styled = cache
            .styled_line(0, Side::Left, Some("rs"), &source, 0)
            .expect("rust should highlight");

        let normalized = crate::text::normalize_content(&source[0]);
        let total: usize = normalized.chars().count();
        assert_eq!(styled.first().map(|(_, range)| range.start), Some(0));
        assert_eq!(styled.last().map(|(_, range)| range.end), Some(total));
        // Ranges are contiguous and ascending.
        for window in styled.windows(2) {
            assert_eq!(window[0].1.end, window[1].1.start);
        }
    }

    #[test]
    fn seeking_backward_after_forward_fill_is_a_cache_hit() {
        let mut cache = HighlightCache::new();
        let source = lines(&["fn a() {}", "fn b() {}", "fn c() {}"]);

        let last = cache
            .styled_line(0, Side::Left, Some("rs"), &source, 2)
            .expect("forward fill")
            .clone();
        let first = cache
            .styled_line(0, Side::Left, Some("rs"), &source, 0)
            .expect("backward seek")
            .clone();

        assert!(!last.is_empty());
        assert!(!first.is_empty());
    }

    #[test]
    fn unknown_language_yields_no_styling() {
        let mut cache = HighlightCache::new();
        let source = lines(&["plain text"]);

        assert!(
            cache
                .styled_line(0, Side::Left, Some("not-a-language"), &source, 0)
                .is_none()
        );
        assert!(cache.styled_line(0, Side::Left, None, &source, 0).is_none());
    }

    #[test]
    fn invalidate_clears_all_entries() {
        let mut cache = HighlightCache::new();
        let source = lines(&["fn main() {}"]);
        cache
            .styled_line(0, Side::Left, Some("rs"), &source, 0)
            .expect("populate");
        assert!(!cache.is_empty());

        cache.invalidate();
        assert!(cache.is_empty());

        // After invalidation the entry is rebuilt from scratch: the same key
        // with no language now resolves to a disabled slot, not stale styling.
        assert!(cache.styled_line(0, Side::Left, None, &source, 0).is_none());
    }

    #[test]
    fn out_of_bounds_line_index_is_none() {
        let mut cache = HighlightCache::new();
        let source = lines(&["fn main() {}"]);
        assert!(
            cache
                .styled_line(0, Side::Left, Some("rs"), &source, 5)
                .is_none()
        );
    }
}

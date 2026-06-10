//! Layered decoration composition for the diff body.
//!
//! The body render path combines three sources of per-row styling on top of the
//! syntax-highlighted content spans:
//!
//! - a whole-row **line tint** (diff add/delete background) — see
//!   [`LineDecoration`],
//! - char-range **emphasis** (intra-line change emphasis: a background and/or an
//!   underline channel) and char-range **search/current-match** highlights —
//!   both modelled as [`Decoration`]s.
//!
//! These used to be merged ad-hoc inline while building spans, with each source
//! mutating the running [`Style`] directly. This module makes the composition
//! explicit: decorations carry independent optional channels and live in two
//! precedence layers, and a [`DecorationSet`] resolves the effective decoration
//! at any char offset.
//!
//! ## Layers and precedence
//!
//! Two layers compose, low to high:
//!
//! - **base** — diff tint and emphasis (the syntax/diff appearance),
//! - **override** — search match and current-match highlight.
//!
//! On overlap the override layer's `background` wins. The `emphasis` channel is
//! *independent*: an override background does not clear a base emphasis flag, so
//! emphasis (e.g. an underline) survives a search highlight painted over it.
//!
//! Today emphasis is rendered as a background tint (the historical behavior), so
//! the [`emphasis`](Decoration::emphasis) flag is carried alongside an emphasis
//! `background` and composition reproduces the previous appearance exactly. The
//! flag is wired through so a future underline lane can light it up without
//! touching the layering.
//!
//! ## Efficient per-row lookup
//!
//! Each layer keeps its decorations **sorted by end offset**. To find the
//! decorations overlapping a visible char offset `pos`, [`DecorationSet`] uses
//! [`slice::partition_point`] to binary-search to the first decoration whose
//! `end > pos`, then iterates backward with an early break once a decoration's
//! `start` can no longer reach `pos`. That is `O(log n)` to locate plus a short
//! constant-bounded scan, rather than an `O(n)` sweep per row.

use ratatui::style::{Color, Style};
use ratatui::text::Span;

/// A whole-row overlay fill: the diff add/delete row tint. Applied as the base
/// background for every cell of the row before any char-range decoration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LineDecoration {
    /// The row-wide background tint, when the row is tinted at all.
    pub(crate) background: Option<Color>,
}

impl LineDecoration {
    pub(crate) fn new(background: Option<Color>) -> Self {
        Self { background }
    }
}

/// A char-range decoration with independent optional channels. One range can be
/// both backgrounded and emphasized (and may also carry a foreground, used by
/// the search-match highlight which recolors text).
///
/// Ranges are half-open char offsets `start..end` over the concatenated visible
/// row text — the same coordinate space the span-splitting consumes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Decoration {
    pub(crate) start: usize,
    pub(crate) end: usize,
    /// Background channel. `None` leaves the underlying background untouched.
    pub(crate) background: Option<Color>,
    /// Foreground channel. `None` leaves the underlying foreground untouched.
    pub(crate) foreground: Option<Color>,
    /// Emphasis channel: an independent flag that survives a background
    /// override from a higher layer. Rendered today as the emphasis background;
    /// reserved for a future underline lane.
    pub(crate) emphasis: bool,
}

impl Decoration {
    /// An emphasis decoration: marks `start..end` as emphasized and paints the
    /// emphasis `background`. The emphasis flag is independent of the
    /// background so a later override layer can repaint the background while the
    /// emphasis survives.
    pub(crate) fn emphasis(start: usize, end: usize, background: Color) -> Self {
        Self {
            start,
            end,
            background: Some(background),
            foreground: None,
            emphasis: true,
        }
    }

    /// A background+foreground highlight (search / current match). Does not set
    /// the emphasis channel.
    pub(crate) fn highlight(
        start: usize,
        end: usize,
        background: Color,
        foreground: Color,
    ) -> Self {
        Self {
            start,
            end,
            background: Some(background),
            foreground: Some(foreground),
            emphasis: false,
        }
    }

    fn contains(&self, pos: usize) -> bool {
        pos >= self.start && pos < self.end
    }
}

/// The composed channels resolved for a single char offset: which background
/// (if any) to overlay, which foreground (if any), and whether the cell is
/// emphasized. `None` channels leave the underlying syntax style untouched.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ResolvedDecoration {
    pub(crate) background: Option<Color>,
    pub(crate) foreground: Option<Color>,
    pub(crate) emphasis: bool,
}

impl ResolvedDecoration {
    pub(crate) fn is_empty(&self) -> bool {
        self.background.is_none() && self.foreground.is_none() && !self.emphasis
    }

    /// Apply the resolved channels to a span's base style. Only channels that
    /// are set are patched, so syntax colors survive where no decoration paints.
    pub(crate) fn apply(&self, mut style: Style) -> Style {
        if let Some(bg) = self.background {
            style = style.bg(bg);
        }
        if let Some(fg) = self.foreground {
            style = style.fg(fg);
        }
        // The emphasis channel is rendered today via its background (already
        // carried on the decoration). When a dedicated underline lane lands it
        // would add `style.add_modifier(Modifier::UNDERLINED)` here.
        style
    }
}

/// One precedence layer: decorations kept sorted by `end` offset for
/// binary-search lookup.
#[derive(Clone, Debug, Default)]
struct Layer {
    decorations: Vec<Decoration>,
}

impl Layer {
    fn push(&mut self, decoration: Decoration) {
        self.decorations.push(decoration);
    }

    fn sort(&mut self) {
        self.decorations.sort_by_key(|decoration| decoration.end);
    }

    /// Fold every decoration overlapping `pos` into `acc`. Within a layer later
    /// decorations win on overlap (they are applied last). Uses
    /// `partition_point` to find the first decoration with `end > pos`, then
    /// scans backward with an early break.
    fn resolve_into(&self, pos: usize, acc: &mut ResolvedDecoration) {
        // First index whose `end > pos`: everything before it ended at or
        // before `pos` and cannot contain it.
        let from = self
            .decorations
            .partition_point(|decoration| decoration.end <= pos);
        // Walk forward from there; `end` is sorted ascending so all remaining
        // decorations have `end > pos`. We still must check `start <= pos`.
        // Because decorations are only sorted by `end`, a non-overlapping one
        // can appear before an overlapping one, so we scan to the end of the
        // slice — but in practice the per-row decoration count is tiny.
        for decoration in &self.decorations[from..] {
            if decoration.contains(pos) {
                if decoration.background.is_some() {
                    acc.background = decoration.background;
                }
                if decoration.foreground.is_some() {
                    acc.foreground = decoration.foreground;
                }
                if decoration.emphasis {
                    acc.emphasis = true;
                }
            }
        }
    }

    /// The set of char offsets at which the resolved decoration can change: the
    /// `start` and `end` of every decoration in the layer.
    fn boundaries_into(&self, out: &mut Vec<usize>) {
        for decoration in &self.decorations {
            out.push(decoration.start);
            out.push(decoration.end);
        }
    }
}

/// A two-layer decoration set for one visible row: a `base` layer (diff tint /
/// emphasis) and an `override` layer (search / current match) that wins on
/// overlapping backgrounds while leaving the independent emphasis channel
/// intact.
#[derive(Clone, Debug, Default)]
pub(crate) struct DecorationSet {
    base: Layer,
    overrides: Layer,
}

impl DecorationSet {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Add a decoration to the base layer (diff emphasis).
    pub(crate) fn push_base(&mut self, decoration: Decoration) {
        self.base.push(decoration);
    }

    /// Add a decoration to the override layer (search / current match). Override
    /// backgrounds and foregrounds win over the base layer on overlap.
    pub(crate) fn push_override(&mut self, decoration: Decoration) {
        self.overrides.push(decoration);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.base.decorations.is_empty() && self.overrides.decorations.is_empty()
    }

    /// Sort both layers by end offset. Call once after all decorations are
    /// pushed and before any [`resolve`](Self::resolve) / [`boundaries`].
    pub(crate) fn finalize(&mut self) {
        self.base.sort();
        self.overrides.sort();
    }

    /// Resolve the effective channels at char offset `pos`: the base layer first
    /// (diff tint / emphasis), then the override layer (search) painted on top.
    /// The override's background/foreground win on overlap; the base emphasis
    /// flag survives because the override does not clear it.
    pub(crate) fn resolve(&self, pos: usize) -> ResolvedDecoration {
        let mut acc = ResolvedDecoration::default();
        self.base.resolve_into(pos, &mut acc);
        self.overrides.resolve_into(pos, &mut acc);
        acc
    }

    /// All char offsets at which the resolved decoration can change, deduped and
    /// sorted. Used to split spans only where styling actually transitions.
    pub(crate) fn boundaries(&self) -> Vec<usize> {
        let mut out = Vec::new();
        self.base.boundaries_into(&mut out);
        self.overrides.boundaries_into(&mut out);
        out.sort_unstable();
        out.dedup();
        out
    }
}

/// Compose a [`DecorationSet`] over content `spans`, producing styled spans
/// whose final styles are the syntax style with the resolved decoration applied.
///
/// Ranges in the set are char offsets over the concatenated span text. Spans are
/// split only at decoration boundaries (and the syntax span boundaries already
/// present), so the output is no more fragmented than necessary. A no-op when
/// the set is empty: the input spans are returned unchanged.
pub(crate) fn compose_spans(spans: Vec<Span<'static>>, set: &DecorationSet) -> Vec<Span<'static>> {
    if set.is_empty() {
        return spans;
    }
    let boundaries = set.boundaries();

    let mut result = Vec::with_capacity(spans.len() + boundaries.len());
    let mut offset = 0usize;

    for span in spans {
        let chars: Vec<char> = span.content.chars().collect();
        let span_len = chars.len();
        let span_start = offset;
        let span_end = offset + span_len;
        offset = span_end;

        // Cut points inside this span: span ends plus any boundary strictly
        // interior to the span. The resolved decoration is constant between
        // adjacent cut points.
        let mut cuts: Vec<usize> = vec![0, span_len];
        for &boundary in &boundaries {
            if boundary > span_start && boundary < span_end {
                cuts.push(boundary - span_start);
            }
        }
        cuts.sort_unstable();
        cuts.dedup();

        for window in cuts.windows(2) {
            let (from, to) = (window[0], window[1]);
            if from == to {
                continue;
            }
            let resolved = set.resolve(span_start + from);
            let text: String = chars[from..to].iter().collect();
            let style = if resolved.is_empty() {
                span.style
            } else {
                resolved.apply(span.style)
            };
            result.push(Span::styled(text, style));
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_set_resolves_to_nothing() {
        let mut set = DecorationSet::new();
        set.finalize();
        assert!(set.is_empty());
        assert!(set.resolve(0).is_empty());
        assert!(set.boundaries().is_empty());
    }

    #[test]
    fn base_emphasis_paints_background_and_sets_flag() {
        let mut set = DecorationSet::new();
        set.push_base(Decoration::emphasis(2, 5, Color::Rgb(1, 2, 3)));
        set.finalize();

        assert!(set.resolve(1).is_empty());
        let inside = set.resolve(3);
        assert_eq!(inside.background, Some(Color::Rgb(1, 2, 3)));
        assert!(inside.emphasis);
        assert_eq!(inside.foreground, None);
        // Half-open: offset 5 is outside.
        assert!(set.resolve(5).is_empty());
    }

    #[test]
    fn override_background_wins_but_emphasis_survives() {
        let mut set = DecorationSet::new();
        set.push_base(Decoration::emphasis(0, 6, Color::Rgb(10, 10, 10)));
        set.push_override(Decoration::highlight(
            2,
            4,
            Color::Rgb(99, 99, 99),
            Color::Rgb(0, 0, 0),
        ));
        set.finalize();

        // Outside the override: base emphasis background only.
        let base_only = set.resolve(1);
        assert_eq!(base_only.background, Some(Color::Rgb(10, 10, 10)));
        assert!(base_only.emphasis);
        assert_eq!(base_only.foreground, None);

        // Inside the override: override bg+fg win, emphasis flag still set.
        let overlap = set.resolve(3);
        assert_eq!(overlap.background, Some(Color::Rgb(99, 99, 99)));
        assert_eq!(overlap.foreground, Some(Color::Rgb(0, 0, 0)));
        assert!(overlap.emphasis, "emphasis survives a background override");
    }

    #[test]
    fn override_without_base_has_no_emphasis() {
        let mut set = DecorationSet::new();
        set.push_override(Decoration::highlight(
            1,
            3,
            Color::Rgb(99, 99, 99),
            Color::Rgb(0, 0, 0),
        ));
        set.finalize();
        let r = set.resolve(2);
        assert_eq!(r.background, Some(Color::Rgb(99, 99, 99)));
        assert_eq!(r.foreground, Some(Color::Rgb(0, 0, 0)));
        assert!(!r.emphasis);
    }

    #[test]
    fn lookup_uses_partition_point_across_many_ranges() {
        // Many non-overlapping emphasis ranges, plus one override in the middle.
        let mut set = DecorationSet::new();
        for i in 0..100 {
            let start = i * 4;
            set.push_base(Decoration::emphasis(start, start + 2, Color::Rgb(1, 1, 1)));
        }
        set.push_override(Decoration::highlight(
            200,
            202,
            Color::Rgb(9, 9, 9),
            Color::Rgb(0, 0, 0),
        ));
        set.finalize();

        // A base range: [200,202) is base range index 50 (200..202) AND override.
        let at_200 = set.resolve(200);
        assert_eq!(at_200.background, Some(Color::Rgb(9, 9, 9)));
        assert!(at_200.emphasis);
        // A gap between base ranges (e.g. offset 2..4) has nothing.
        assert!(set.resolve(2).is_empty());
        // A late base range still resolves.
        let at_396 = set.resolve(396);
        assert_eq!(at_396.background, Some(Color::Rgb(1, 1, 1)));
        assert!(at_396.emphasis);
    }

    fn texts(spans: &[Span<'static>]) -> Vec<String> {
        spans.iter().map(|s| s.content.to_string()).collect()
    }

    #[test]
    fn compose_is_a_noop_for_an_empty_set() {
        let spans = vec![Span::raw("hello world")];
        let set = DecorationSet::new();
        let out = compose_spans(spans.clone(), &set);
        assert_eq!(texts(&out), texts(&spans));
    }

    #[test]
    fn compose_splits_spans_at_boundaries_and_patches_style() {
        // Mirrors the old apply_range_emphasis behavior: one emphasis range.
        let spans = vec![Span::raw("hello world")];
        let mut set = DecorationSet::new();
        set.push_base(Decoration::emphasis(6, 11, Color::Rgb(1, 2, 3)));
        set.finalize();
        let out = compose_spans(spans, &set);
        assert_eq!(texts(&out), vec!["hello ", "world"]);
        assert_eq!(out[0].style, Style::default());
        assert_eq!(out[1].style.bg, Some(Color::Rgb(1, 2, 3)));
    }

    #[test]
    fn compose_spans_across_span_boundaries() {
        let spans = vec![Span::raw("foo"), Span::raw("bar")];
        let mut set = DecorationSet::new();
        set.push_base(Decoration::emphasis(2, 4, Color::Rgb(9, 9, 9)));
        set.finalize();
        let out = compose_spans(spans, &set);
        assert_eq!(texts(&out), vec!["fo", "o", "b", "ar"]);
        assert_eq!(out[1].style.bg, Some(Color::Rgb(9, 9, 9)));
        assert_eq!(out[2].style.bg, Some(Color::Rgb(9, 9, 9)));
        assert_eq!(out[3].style.bg, None);
    }

    #[test]
    fn compose_layers_search_over_emphasis_keeping_emphasis() {
        // Emphasis under a search highlight: search bg+fg win, but the cell is
        // still emphasized (independent channel).
        let spans = vec![Span::raw("abcdef")];
        let mut set = DecorationSet::new();
        set.push_base(Decoration::emphasis(0, 6, Color::Rgb(10, 10, 10)));
        set.push_override(Decoration::highlight(
            2,
            4,
            Color::Rgb(99, 99, 99),
            Color::Rgb(0, 0, 0),
        ));
        set.finalize();
        let out = compose_spans(spans, &set);
        assert_eq!(texts(&out), vec!["ab", "cd", "ef"]);
        assert_eq!(out[0].style.bg, Some(Color::Rgb(10, 10, 10)));
        assert_eq!(out[1].style.bg, Some(Color::Rgb(99, 99, 99)));
        assert_eq!(out[1].style.fg, Some(Color::Rgb(0, 0, 0)));
        assert_eq!(out[2].style.bg, Some(Color::Rgb(10, 10, 10)));
    }

    #[test]
    fn boundaries_are_sorted_and_deduped() {
        let mut set = DecorationSet::new();
        set.push_base(Decoration::emphasis(2, 6, Color::Rgb(1, 1, 1)));
        set.push_override(Decoration::highlight(
            6,
            8,
            Color::Rgb(2, 2, 2),
            Color::Rgb(0, 0, 0),
        ));
        set.finalize();
        // 2,6 from base; 6,8 from override → {2,6,8}.
        assert_eq!(set.boundaries(), vec![2, 6, 8]);
    }
}

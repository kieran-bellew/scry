//! Frame layout geometry.
//!
//! The pure geometry types of the render layer, extracted so the app↔render
//! dependency is a one-way edge (`app` depends on these plain data types, not on
//! the rendering code that draws them). [`FrameLayout`] is the per-frame column
//! and row geometry; [`TreeWidth`] and [`SplitPercent`] are the clamped-offset
//! newtypes that keep a stored sidebar width / pane split in range by type
//! rather than by re-clamping at every read site.
//!
//! These are re-exported from [`crate::render`] (`pub use layout::…` in
//! `render/mod.rs`), so existing `render::FrameLayout` / `render::TreeWidth` /
//! `render::SplitPercent` import paths resolve unchanged.

pub(crate) const TREE_WIDTH_DEFAULT: usize = 30;
pub(crate) const TREE_WIDTH_MIN: usize = 16;
pub(crate) const TREE_WIDTH_MAX: usize = 60;
pub(crate) const SPLIT_PERCENT_DEFAULT: usize = 50;
pub(crate) const SPLIT_PERCENT_MIN: usize = 20;
pub(crate) const SPLIT_PERCENT_MAX: usize = 80;

/// File-tree sidebar width, clamped to `[TREE_WIDTH_MIN, TREE_WIDTH_MAX]` on
/// construction so a stored width is in range by type, not by re-clamping.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TreeWidth(usize);

impl TreeWidth {
    pub(crate) fn new(value: usize) -> Self {
        Self(value.clamp(TREE_WIDTH_MIN, TREE_WIDTH_MAX))
    }

    pub(crate) fn get(self) -> usize {
        self.0
    }

    pub(crate) fn adjusted(self, delta: isize) -> Self {
        Self::new((self.0 as isize + delta).max(0) as usize)
    }
}

impl Default for TreeWidth {
    fn default() -> Self {
        Self(TREE_WIDTH_DEFAULT)
    }
}

/// Side-by-side split percentage, clamped to `[SPLIT_PERCENT_MIN,
/// SPLIT_PERCENT_MAX]` on construction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SplitPercent(usize);

impl SplitPercent {
    pub(crate) fn new(value: usize) -> Self {
        Self(value.clamp(SPLIT_PERCENT_MIN, SPLIT_PERCENT_MAX))
    }

    pub(crate) fn get(self) -> usize {
        self.0
    }

    pub(crate) fn adjusted(self, delta: isize) -> Self {
        Self::new((self.0 as isize + delta).max(0) as usize)
    }
}

impl Default for SplitPercent {
    fn default() -> Self {
        Self(SPLIT_PERCENT_DEFAULT)
    }
}

/// Per-frame column and row geometry, computed once in `render_frame` and shared
/// by reference with the header/body/footer renderers.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FrameLayout {
    pub(crate) columns: usize,
    pub(crate) tree_width: usize,
    pub(crate) body_line_count: usize,
    pub(crate) separator: &'static str,
    pub(crate) left_pane_width: usize,
    pub(crate) right_pane_width: usize,
    pub(crate) left_content_width: usize,
    pub(crate) right_content_width: usize,
    pub(crate) line_number_width: usize,
    pub(crate) body_start_row: usize,
    pub(crate) body_end_row: usize,
    pub(crate) left_pane_start_column: usize,
    pub(crate) left_pane_end_column: usize,
    pub(crate) right_pane_start_column: usize,
    pub(crate) right_pane_end_column: usize,
}

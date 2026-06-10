//! Shared data types passed between the pipeline layers.
//!
//! Includes [`ResolvedComparison`], [`DiffFileDescriptor`] (with
//! `identity_path()` for rename-stable keying), [`DiffFileView`] (unified rows,
//! row-aligned side-by-side rows, per-side emphasis), the [`UnifiedRow`] /
//! [`UnifiedRowKind`] model, and [`ViewMode`] / [`PaneSide`]. These types are
//! produced by `diff`/`git` and consumed read-only by `render`.

use std::{
    collections::{HashMap, HashSet},
    fmt::{self, Display},
};

use clap::ValueEnum;

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum ThemeMode {
    #[value(name = "auto")]
    Auto,
    #[value(name = "dark")]
    Dark,
    #[value(name = "light")]
    Light,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum StrategyArg {
    #[value(name = "upstream-ahead")]
    UpstreamAhead,
    #[value(name = "range")]
    Range,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StrategyId {
    UpstreamAhead,
    Range,
    OnlyUncommitted,
}

impl Display for StrategyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StrategyId::UpstreamAhead => write!(f, "upstream-ahead"),
            StrategyId::Range => write!(f, "range"),
            StrategyId::OnlyUncommitted => write!(f, "only-uncommitted"),
        }
    }
}

impl From<StrategyArg> for StrategyId {
    fn from(value: StrategyArg) -> Self {
        match value {
            StrategyArg::UpstreamAhead => StrategyId::UpstreamAhead,
            StrategyArg::Range => StrategyId::Range,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FileContentSource {
    Commit,
    WorkingTree,
    Missing,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LineHighlightKind {
    None,
    Deleted,
    Added,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PaneSide {
    Left,
    Right,
}

/// A 1-based line number, as users and editors count lines — distinct from the
/// 0-based row/index used internally for slices and `UnifiedRow`. Keeping the
/// two in separate types forces every crossing to go through an explicit
/// conversion instead of a bare `+ 1` scattered across modules.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub(crate) struct LineNumber(usize);

impl LineNumber {
    /// Wrap a value that is already 1-based (e.g. parsed from a note file).
    pub(crate) fn from_one_based(value: usize) -> Self {
        Self(value)
    }

    /// The 1-based line that contains the 0-based `row_index`.
    pub(crate) fn from_row_index(row_index: usize) -> Self {
        Self(row_index + 1)
    }
}

impl fmt::Display for LineNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ResolvedComparison {
    pub(crate) strategy_id: StrategyId,
    pub(crate) base_ref: String,
    pub(crate) head_ref: String,
    pub(crate) base_commit: String,
    pub(crate) head_commit: String,
    pub(crate) summary: String,
    pub(crate) details: Vec<String>,
    pub(crate) ahead_count: Option<usize>,
    pub(crate) includes_uncommitted: bool,
    /// Optional git pathspecs (`scry -- <pathspec>...`) limiting the diff to
    /// matching paths. Appended after `--` in the underlying `git` invocations
    /// and folded into the comparison scope key so a pathspec-limited view caches
    /// independently from the full diff. Empty means "no path filter".
    pub(crate) pathspec: Vec<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct DiffFileDescriptor {
    pub(crate) raw_status: String,
    pub(crate) display_path: String,
    pub(crate) base_path: Option<String>,
    pub(crate) head_path: Option<String>,
    pub(crate) base_source: FileContentSource,
    pub(crate) head_source: FileContentSource,
}

#[derive(Clone, Debug)]
pub(crate) struct DiffFileView {
    pub(crate) descriptor: DiffFileDescriptor,
    pub(crate) review_key: String,
    pub(crate) left_lines: Vec<String>,
    pub(crate) right_lines: Vec<String>,
    pub(crate) left_language: Option<String>,
    pub(crate) right_language: Option<String>,
    pub(crate) left_deleted_line_indexes: HashSet<usize>,
    pub(crate) right_added_line_indexes: HashSet<usize>,
    /// Widest normalized line in display COLUMNS (not chars) — the unit of
    /// horizontal scrolling and pane-offset clamping.
    pub(crate) left_max_content_length: usize,
    pub(crate) right_max_content_length: usize,
    pub(crate) unified_rows: Vec<UnifiedRow>,
    /// Side-by-side row model: like unified_rows but the k-th deleted line of
    /// a hunk shares a row with the k-th added line, so the panes never drift.
    pub(crate) aligned_rows: Vec<UnifiedRow>,
    /// Char ranges (on tab-normalized text) of the changed portions of paired
    /// modified lines, keyed by line index. Multiple ranges per line: two
    /// separated edits emphasize two spans, not everything between them.
    pub(crate) left_line_emphasis: HashMap<usize, Vec<(usize, usize)>>,
    pub(crate) right_line_emphasis: HashMap<usize, Vec<(usize, usize)>>,
}

impl DiffFileDescriptor {
    /// Stable identity for path-keyed state (reviewed/changed-since/notes):
    /// the head path when it exists, so a rename ("old -> new" display path)
    /// keys by where the file lives now, not by the rename arrow string.
    pub(crate) fn identity_path(&self) -> &str {
        self.head_path.as_deref().unwrap_or(&self.display_path)
    }
}

impl DiffFileView {
    /// The display-row model for the given view: unified rows or aligned
    /// side-by-side rows. Both views are row-indexed over these.
    pub(crate) fn rows_for_mode(&self, view_mode: ViewMode) -> &[UnifiedRow] {
        match view_mode {
            ViewMode::Unified => &self.unified_rows,
            ViewMode::SideBySide => &self.aligned_rows,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PaneOffsets {
    pub(crate) left: usize,
    pub(crate) right: usize,
}

#[derive(Clone, Debug)]
pub(crate) struct FileLineHighlights {
    pub(crate) left_deleted_line_indexes: HashSet<usize>,
    pub(crate) right_added_line_indexes: HashSet<usize>,
    pub(crate) hunks: Vec<HunkSpan>,
}

/// One `@@ -old_start,old_count +new_start,new_count @@` header from a
/// zero-context patch. Starts are 1-based as emitted by git; a zero count
/// means the start references the line *before* the insertion/deletion point.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct HunkSpan {
    pub(crate) old_start: usize,
    pub(crate) old_count: usize,
    pub(crate) new_start: usize,
    pub(crate) new_count: usize,
}

impl HunkSpan {
    /// 0-based index of the first old-side line the hunk anchors to. For a
    /// deletion/change this is `old_start - 1`; a pure insertion
    /// (`old_count == 0`) is reported against the line *before* the insertion
    /// point, so its anchor is `old_start` itself.
    pub(crate) fn old_anchor(&self) -> usize {
        if self.old_count > 0 {
            self.old_start.saturating_sub(1)
        } else {
            self.old_start
        }
    }

    /// 0-based index of the first new-side line the hunk anchors to (mirror of
    /// [`old_anchor`](Self::old_anchor) on the new side).
    pub(crate) fn new_anchor(&self) -> usize {
        if self.new_count > 0 {
            self.new_start.saturating_sub(1)
        } else {
            self.new_start
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UnifiedRowKind {
    Context,
    Deleted,
    Added,
    /// Aligned view only: a deletion and its replacement on the same row.
    Changed,
}

/// A single display row of the unified view. Context rows reference a line in
/// both files; deleted rows reference only the base file, added rows only the
/// head file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct UnifiedRow {
    pub(crate) kind: UnifiedRowKind,
    pub(crate) left_index: Option<usize>,
    pub(crate) right_index: Option<usize>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ViewMode {
    #[default]
    SideBySide,
    Unified,
}

#[cfg(test)]
mod tests {
    use super::{DiffFileDescriptor, FileContentSource, HunkSpan};

    fn descriptor(display: &str, head: Option<&str>) -> DiffFileDescriptor {
        DiffFileDescriptor {
            raw_status: "M".to_string(),
            display_path: display.to_string(),
            base_path: None,
            head_path: head.map(str::to_string),
            base_source: FileContentSource::Commit,
            head_source: FileContentSource::Commit,
        }
    }

    #[test]
    fn identity_path_prefers_head_path_then_falls_back_to_display_path() {
        // A rename keeps state keyed by where the file lives now (head path).
        assert_eq!(
            descriptor("old.rs -> new.rs", Some("new.rs")).identity_path(),
            "new.rs"
        );
        // A deletion has no head path, so the display path keys it.
        assert_eq!(descriptor("gone.rs", None).identity_path(), "gone.rs");
    }

    #[test]
    fn hunk_anchors_are_zero_based_with_insertion_special_case() {
        let change = HunkSpan {
            old_start: 5,
            old_count: 2,
            new_start: 8,
            new_count: 3,
        };
        assert_eq!(change.old_anchor(), 4);
        assert_eq!(change.new_anchor(), 7);

        // A pure insertion (old_count == 0) anchors at old_start, not -1.
        let insertion = HunkSpan {
            old_start: 3,
            old_count: 0,
            new_start: 4,
            new_count: 2,
        };
        assert_eq!(insertion.old_anchor(), 3);
        assert_eq!(insertion.new_anchor(), 3);
    }
}

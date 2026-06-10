//! Folding of unchanged regions and the raw-line ↔ display-row mapping.
//!
//! Long runs of unchanged context collapse into [`BodyRow::Fold`] markers
//! (3 context lines kept around every change). This introduces a display-row
//! coordinate space distinct from raw file lines; this module is the single
//! source of truth for converting between them (`display_row_for_line`,
//! `raw_line_at`), so search and hunk navigation stay correct under folding.

use std::collections::HashSet;
use std::ops::Range;

use rangemap::RangeMap;

use crate::coords::{DisplayRow, RawLine};
use crate::model::{DiffFileView, UnifiedRowKind, ViewMode};
use crate::render::get_visible_line_count;

/// Lines of context kept visible around each change when folding.
const FOLD_CONTEXT_LINES: usize = 3;
/// Minimum hidden-run length worth replacing with a fold marker.
const MIN_FOLD_LINES: usize = 4;

/// One renderable body row: either a real content row (by raw index into the
/// active view's row space) or a fold marker standing in for hidden rows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BodyRow {
    Line(usize),
    Fold { first: usize, hidden: usize },
}

/// Half-open overlap predicate: do (non-empty) ranges `a` and `b` cross?
///
/// True iff they share at least one element. Touching at a shared boundary
/// (`0..3` and `3..6`) does **not** straddle, matching the half-open `Range`
/// convention used throughout the fold coordinate space. This is the hit-test
/// used to decide whether a requested visible range crosses a collapsed fold
/// (e.g. expand-fold under a click).
///
/// Exposed for the forthcoming expand-fold hit-test / coordinate-newtype work;
/// already used internally by [`FoldIndex::fold_straddling`].
#[allow(dead_code)]
pub(crate) fn straddles(a: Range<usize>, b: Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

/// O(log n) raw-line ↔ display-row mapping for a built [`BodyRow`] slice.
///
/// Each body row covers a contiguous span of raw lines: a [`BodyRow::Line`]
/// covers exactly one, a [`BodyRow::Fold`] covers its whole collapsed block.
/// Both `raw → display` and `display → raw` are stored as [`RangeMap`]s keyed
/// on the half-open raw / display spans, so coordinate lookups and fold
/// overlap ("does this visible range straddle a collapsed block?") are
/// logarithmic rather than a linear walk of the slice.
///
/// The map is built once from the slice (O(n), the slice already cost that to
/// produce) and then answers any number of queries in O(log n) — the win is in
/// the hot per-frame render/hit-test paths that query it repeatedly.
pub(crate) struct FoldIndex {
    /// `raw-line span -> (display row, first raw line of the span)`.
    raw_to_display: RangeMap<usize, (usize, usize)>,
    /// `display row -> (first raw line, raw span len)`.
    display_to_raw: RangeMap<usize, (usize, usize)>,
    /// Raw-line spans that are collapsed into a fold marker. Read by the
    /// straddle / block-bounds queries below (exposed for future callers).
    #[allow(dead_code)]
    folds: RangeMap<usize, ()>,
    /// Total raw lines covered (for clamping past-the-end queries).
    raw_len: usize,
    /// Total display rows (for clamping past-the-end queries).
    display_len: usize,
}

impl FoldIndex {
    pub(crate) fn new(rows: &[BodyRow]) -> Self {
        let mut raw_to_display = RangeMap::new();
        let mut display_to_raw = RangeMap::new();
        let mut folds = RangeMap::new();
        let mut next_raw = 0usize;

        for (display_index, row) in rows.iter().enumerate() {
            let (first_raw, span) = match row {
                BodyRow::Line(raw) => (*raw, 1),
                BodyRow::Fold { hidden, .. } => (next_raw, *hidden),
            };
            let raw_range = first_raw..first_raw + span;
            raw_to_display.insert(raw_range.clone(), (display_index, first_raw));
            display_to_raw.insert(display_index..display_index + 1, (first_raw, span));
            if matches!(row, BodyRow::Fold { .. }) {
                folds.insert(raw_range, ());
            }
            next_raw = first_raw + span;
        }

        Self {
            raw_to_display,
            display_to_raw,
            folds,
            raw_len: next_raw,
            display_len: rows.len(),
        }
    }

    /// Display row showing `raw_line`, or the fold marker hiding it.
    pub(crate) fn display_row_for_line(&self, raw_line: RawLine) -> DisplayRow {
        if let Some((display_index, _)) = self.raw_to_display.get(&raw_line.get()) {
            return DisplayRow::new(*display_index);
        }
        // Past the last covered raw line: clamp to the final display row,
        // matching the linear scan's fall-through.
        DisplayRow::new(self.display_len.saturating_sub(1))
    }

    /// First raw line at or after the given display row (for re-anchoring
    /// after a fold toggle).
    pub(crate) fn raw_line_at(&self, display_row: DisplayRow) -> RawLine {
        if let Some((first_raw, _)) = self.display_to_raw.get(&display_row.get()) {
            return RawLine::new(*first_raw);
        }
        // Past the last display row: the scan returns the next raw line, i.e.
        // one past the end of the covered region.
        RawLine::new(self.raw_len)
    }

    /// The collapsed block a `visible` raw range straddles, if any.
    ///
    /// Returns the **whole** collapsed block's bounds (never a slice of it), so
    /// callers expanding a partially-visible fold snap to the full block. If
    /// the range crosses more than one fold, the first (lowest) is returned.
    ///
    /// Exposed for the forthcoming expand-fold hit-test work (no in-tree caller
    /// yet); covered by tests.
    #[allow(dead_code)]
    pub(crate) fn fold_straddling(&self, visible: Range<usize>) -> Option<Range<usize>> {
        self.folds
            .overlapping(&visible)
            .map(|(block, ())| block.clone())
            .find(|block| straddles(visible.clone(), block.clone()))
    }
}

/// Bounds of the whole collapsed block containing `raw_line`, if it is hidden.
///
/// Used when partially expanding a fold: invalidation must snap to the entire
/// collapsed block (`min(start, visible_start)..max(end, visible_end)`), never
/// slice the middle out. Returns `None` for a visible (non-collapsed) line.
///
/// Exposed for the forthcoming partial-fold invalidation work (no in-tree
/// caller yet); covered by tests.
#[allow(dead_code)]
pub(crate) fn fold_block_bounds(rows: &[BodyRow], raw_line: usize) -> Option<Range<usize>> {
    FoldIndex::new(rows)
        .folds
        .get_key_value(&raw_line)
        .map(|(block, ())| block.clone())
}

fn is_changed_row(file: &DiffFileView, view_mode: ViewMode, row: usize) -> bool {
    file.rows_for_mode(view_mode)
        .get(row)
        .is_some_and(|row| row.kind != UnifiedRowKind::Context)
}

/// Build the display rows for a file: all rows when folding is off or the
/// file has no changes; otherwise changed rows plus context, with long
/// unchanged runs collapsed into fold markers.
pub(crate) fn build_display_rows(
    file: &DiffFileView,
    view_mode: ViewMode,
    fold_unchanged: bool,
    expanded_folds: &HashSet<usize>,
) -> Vec<BodyRow> {
    let total = get_visible_line_count(file, view_mode);

    let changed: Vec<usize> = (0..total)
        .filter(|row| is_changed_row(file, view_mode, *row))
        .collect();

    if !fold_unchanged || changed.is_empty() {
        return (0..total).map(BodyRow::Line).collect();
    }

    let mut keep = vec![false; total];
    for row in &changed {
        let start = row.saturating_sub(FOLD_CONTEXT_LINES);
        let end = (row + FOLD_CONTEXT_LINES + 1).min(total);
        for flag in keep.iter_mut().take(end).skip(start) {
            *flag = true;
        }
    }

    let mut rows = Vec::with_capacity(total);
    let mut index = 0;
    while index < total {
        if keep[index] {
            rows.push(BodyRow::Line(index));
            index += 1;
            continue;
        }
        let run_start = index;
        while index < total && !keep[index] {
            index += 1;
        }
        let run_len = index - run_start;
        if run_len >= MIN_FOLD_LINES && !expanded_folds.contains(&run_start) {
            rows.push(BodyRow::Fold {
                first: run_start,
                hidden: run_len,
            });
        } else {
            for row in run_start..index {
                rows.push(BodyRow::Line(row));
            }
        }
    }

    rows
}

pub(crate) fn build_hunk_start_lines(file: &DiffFileView, view_mode: ViewMode) -> Vec<RawLine> {
    let rows = file.rows_for_mode(view_mode);
    rows.iter()
        .enumerate()
        .filter(|(index, row)| {
            row.kind != UnifiedRowKind::Context
                && (*index == 0 || rows[index - 1].kind == UnifiedRowKind::Context)
        })
        .map(|(index, _)| RawLine::new(index))
        .collect()
}

/// Display row showing `raw_line`, or the fold marker hiding it.
///
/// Backed by [`FoldIndex`] so the mapping is a single source of truth shared
/// with hit-testing. Callers that query repeatedly against the same slice
/// should build a [`FoldIndex`] once and reuse it for the O(log n) win.
pub(crate) fn display_row_for_line(rows: &[BodyRow], raw_line: RawLine) -> DisplayRow {
    FoldIndex::new(rows).display_row_for_line(raw_line)
}

/// First raw line at or after the given display row (for re-anchoring after
/// a fold toggle).
pub(crate) fn raw_line_at(rows: &[BodyRow], display_row: DisplayRow) -> RawLine {
    FoldIndex::new(rows).raw_line_at(display_row)
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use super::{
        BodyRow, FoldIndex, build_display_rows, display_row_for_line, fold_block_bounds,
        raw_line_at, straddles,
    };
    use crate::coords::{DisplayRow, RawLine};
    use crate::model::{DiffFileDescriptor, DiffFileView, FileContentSource, ViewMode};

    fn file_with_change_at(changed_line: usize, total: usize) -> DiffFileView {
        let lines: Vec<String> = (0..total).map(|i| format!("line-{i}")).collect();
        DiffFileView {
            descriptor: DiffFileDescriptor {
                raw_status: "M".to_string(),
                display_path: "f.rs".to_string(),
                base_path: Some("f.rs".to_string()),
                head_path: Some("f.rs".to_string()),
                base_source: FileContentSource::Commit,
                head_source: FileContentSource::Commit,
            },
            review_key: "k".to_string(),
            left_lines: lines.clone(),
            right_lines: lines,
            left_language: None,
            right_language: None,
            left_deleted_line_indexes: [changed_line].into_iter().collect(),
            right_added_line_indexes: HashSet::new(),
            left_max_content_length: 0,
            right_max_content_length: 0,
            unified_rows: Vec::new(),
            aligned_rows: (0..total)
                .map(|index| crate::model::UnifiedRow {
                    kind: if index == changed_line {
                        crate::model::UnifiedRowKind::Changed
                    } else {
                        crate::model::UnifiedRowKind::Context
                    },
                    left_index: Some(index),
                    right_index: Some(index),
                })
                .collect(),
            left_line_emphasis: HashMap::new(),
            right_line_emphasis: HashMap::new(),
        }
    }

    #[test]
    fn folds_long_unchanged_runs_keeping_context() {
        // Change at 10 of 30: fold 0-6, keep 7-13, fold 14-29.
        let file = file_with_change_at(10, 30);
        let rows = build_display_rows(&file, ViewMode::SideBySide, true, &HashSet::new());

        assert_eq!(
            rows[0],
            BodyRow::Fold {
                first: 0,
                hidden: 7
            }
        );
        assert_eq!(rows[1], BodyRow::Line(7));
        assert_eq!(rows[7], BodyRow::Line(13));
        assert_eq!(
            rows[8],
            BodyRow::Fold {
                first: 14,
                hidden: 16
            }
        );
        assert_eq!(rows.len(), 9);
    }

    #[test]
    fn expanded_fold_shows_its_lines() {
        let file = file_with_change_at(10, 30);
        let expanded: HashSet<usize> = [0].into_iter().collect();

        let rows = build_display_rows(&file, ViewMode::SideBySide, true, &expanded);

        // Leading run expanded into lines 0-6; trailing fold remains.
        assert_eq!(rows[0], BodyRow::Line(0));
        assert_eq!(rows[6], BodyRow::Line(6));
        assert_eq!(
            rows[14],
            BodyRow::Fold {
                first: 14,
                hidden: 16
            }
        );
    }

    #[test]
    fn folding_disabled_shows_every_row() {
        let file = file_with_change_at(10, 30);
        let rows = build_display_rows(&file, ViewMode::SideBySide, false, &HashSet::new());

        assert_eq!(rows.len(), 30);
        assert_eq!(rows[0], BodyRow::Line(0));
    }

    #[test]
    fn unchanged_file_is_not_folded() {
        let mut file = file_with_change_at(0, 5);
        file.left_deleted_line_indexes.clear();
        let rows = build_display_rows(&file, ViewMode::SideBySide, true, &HashSet::new());

        assert_eq!(rows.len(), 5);
    }

    #[test]
    fn display_row_lookup_maps_visible_and_hidden_lines() {
        let file = file_with_change_at(10, 30);
        let rows = build_display_rows(&file, ViewMode::SideBySide, true, &HashSet::new());

        // Hidden line 3 maps to the leading fold (row 0).
        assert_eq!(
            display_row_for_line(&rows, RawLine::new(3)),
            DisplayRow::new(0)
        );
        // Visible line 10 maps to its display row: fold + (10 - 7) + 1.
        assert_eq!(
            display_row_for_line(&rows, RawLine::new(10)),
            DisplayRow::new(4)
        );
        assert_eq!(raw_line_at(&rows, DisplayRow::new(4)), RawLine::new(10));
        // Fold row re-anchors to its first hidden line.
        assert_eq!(raw_line_at(&rows, DisplayRow::new(0)), RawLine::new(0));
    }

    #[test]
    fn fold_index_agrees_with_linear_scan() {
        // Two changes (10 and 40 of 60) produce a leading fold, a middle fold,
        // and a trailing fold — exercise the index against the linear scans for
        // every raw line and every display row.
        let mut file = file_with_change_at(10, 60);
        file.left_deleted_line_indexes = [10, 40].into_iter().collect();
        for index in [10usize, 40] {
            file.aligned_rows[index].kind = crate::model::UnifiedRowKind::Changed;
        }
        let rows = build_display_rows(&file, ViewMode::SideBySide, true, &HashSet::new());
        let index = FoldIndex::new(&rows);

        for raw in 0..60 {
            let raw = RawLine::new(raw);
            assert_eq!(
                index.display_row_for_line(raw),
                display_row_for_line(&rows, raw),
                "raw line {raw}",
            );
        }
        for display in 0..rows.len() {
            let display = DisplayRow::new(display);
            assert_eq!(
                index.raw_line_at(display),
                raw_line_at(&rows, display),
                "display row {display}",
            );
        }
        // Past-the-end queries clamp the same way the scans do.
        assert_eq!(
            index.display_row_for_line(RawLine::new(999)),
            display_row_for_line(&rows, RawLine::new(999)),
        );
        assert_eq!(
            index.raw_line_at(DisplayRow::new(999)),
            raw_line_at(&rows, DisplayRow::new(999))
        );
    }

    #[test]
    fn straddle_predicate_matches_half_open_overlap() {
        // Touching at a shared boundary does not overlap (half-open ranges).
        assert!(!straddles(0..3, 3..6));
        assert!(!straddles(3..6, 0..3));
        // Genuine overlap in either direction straddles.
        assert!(straddles(0..4, 3..6));
        assert!(straddles(3..6, 0..4));
        // Containment straddles.
        assert!(straddles(2..3, 0..10));
        assert!(straddles(0..10, 2..3));
        // Disjoint ranges do not straddle.
        assert!(!straddles(0..3, 5..8));
        assert!(!straddles(5..8, 0..3));
    }

    #[test]
    fn fold_index_reports_collapsed_block_a_visible_range_straddles() {
        // Change at 10 of 30: leading fold covers raw 0..7, trailing fold 14..30.
        let file = file_with_change_at(10, 30);
        let rows = build_display_rows(&file, ViewMode::SideBySide, true, &HashSet::new());
        let index = FoldIndex::new(&rows);

        // A visible raw range crossing the leading fold reports it.
        assert_eq!(index.fold_straddling(5..9), Some(0..7));
        // A range fully inside the visible region straddles no fold.
        assert_eq!(index.fold_straddling(8..12), None);
        // Touching the trailing fold's start boundary does not straddle.
        assert_eq!(index.fold_straddling(10..14), None);
        // Crossing into the trailing fold reports it.
        assert_eq!(index.fold_straddling(13..16), Some(14..30));
    }

    #[test]
    fn partial_expansion_snaps_to_whole_collapsed_block() {
        // The leading fold collapses the WHOLE run 0..7. Expanding it must
        // invalidate the whole block's bounds, never a slice of the middle.
        let file = file_with_change_at(10, 30);
        let rows = build_display_rows(&file, ViewMode::SideBySide, true, &HashSet::new());

        // The block bounds for any raw line inside the leading fold are 0..7.
        for raw in 0..7 {
            assert_eq!(fold_block_bounds(&rows, raw), Some(0..7), "raw {raw}");
        }
        // A visible line is not part of any collapsed block.
        assert_eq!(fold_block_bounds(&rows, 10), None);

        // Snapping a partial slice (3..5) against the block widens to 0..7,
        // i.e. min(start, block.start)..max(end, block.end).
        let block = fold_block_bounds(&rows, 4).expect("inside fold");
        let snapped = (3.min(block.start))..(5.max(block.end));
        assert_eq!(snapped, 0..7);
    }
}

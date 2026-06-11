//! Folding of unchanged regions and the raw-line ↔ display-row mapping.
//!
//! Long runs of unchanged context collapse into [`BodyRow::Fold`] markers
//! (3 context lines kept around every change). This introduces a display-row
//! coordinate space distinct from raw file lines; this module is the single
//! source of truth for converting between them (`display_row_for_line`,
//! `raw_line_at`), so search and hunk navigation stay correct under folding.

use std::collections::HashSet;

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

/// O(log n) raw-line ↔ display-row mapping for a built [`BodyRow`] slice.
///
/// Each body row covers a contiguous span of raw lines: a [`BodyRow::Line`]
/// covers exactly one, a [`BodyRow::Fold`] covers its whole collapsed block.
/// Both `raw → display` and `display → raw` are stored as [`RangeMap`]s keyed
/// on the half-open raw / display spans, so coordinate lookups are logarithmic
/// rather than a linear walk of the slice.
///
/// The map is built once from the slice (O(n), the slice already cost that to
/// produce) and then answers any number of queries in O(log n) — the win is in
/// the hot per-frame render/hit-test paths that query it repeatedly.
pub(crate) struct FoldIndex {
    /// `raw-line span -> (display row, first raw line of the span)`.
    raw_to_display: RangeMap<usize, (usize, usize)>,
    /// `display row -> (first raw line, raw span len)`.
    display_to_raw: RangeMap<usize, (usize, usize)>,
    /// Total raw lines covered (for clamping past-the-end queries).
    raw_len: usize,
    /// Total display rows (for clamping past-the-end queries).
    display_len: usize,
}

impl FoldIndex {
    pub(crate) fn new(rows: &[BodyRow]) -> Self {
        let mut raw_to_display = RangeMap::new();
        let mut display_to_raw = RangeMap::new();
        let mut next_raw = 0usize;

        for (display_index, row) in rows.iter().enumerate() {
            let (first_raw, span) = match row {
                BodyRow::Line(raw) => (*raw, 1),
                BodyRow::Fold { hidden, .. } => (next_raw, *hidden),
            };
            let raw_range = first_raw..first_raw + span;
            raw_to_display.insert(raw_range, (display_index, first_raw));
            display_to_raw.insert(display_index..display_index + 1, (first_raw, span));
            next_raw = first_raw + span;
        }

        Self {
            raw_to_display,
            display_to_raw,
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

    use super::{BodyRow, FoldIndex, build_display_rows, display_row_for_line, raw_line_at};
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
}

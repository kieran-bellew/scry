//! Folding of unchanged regions and the raw-line ↔ display-row mapping.
//!
//! Long runs of unchanged context collapse into [`BodyRow::Fold`] markers
//! (3 context lines kept around every change). This introduces a display-row
//! coordinate space distinct from raw file lines; this module is the single
//! source of truth for converting between them (`display_row_for_line`,
//! `raw_line_at`), so search and hunk navigation stay correct under folding.

use std::collections::HashSet;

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

pub(crate) fn build_hunk_start_lines(file: &DiffFileView, view_mode: ViewMode) -> Vec<usize> {
    let rows = file.rows_for_mode(view_mode);
    rows.iter()
        .enumerate()
        .filter(|(index, row)| {
            row.kind != UnifiedRowKind::Context
                && (*index == 0 || rows[index - 1].kind == UnifiedRowKind::Context)
        })
        .map(|(index, _)| index)
        .collect()
}

/// Display row showing `raw_line`, or the fold marker hiding it.
pub(crate) fn display_row_for_line(rows: &[BodyRow], raw_line: usize) -> usize {
    let mut next_raw = 0usize;
    for (display_index, row) in rows.iter().enumerate() {
        match row {
            BodyRow::Line(raw) => {
                if *raw >= raw_line {
                    return display_index;
                }
                next_raw = raw + 1;
            }
            BodyRow::Fold { hidden, .. } => {
                if raw_line < next_raw + hidden {
                    return display_index;
                }
                next_raw += hidden;
            }
        }
    }
    rows.len().saturating_sub(1)
}

/// First raw line at or after the given display row (for re-anchoring after
/// a fold toggle).
pub(crate) fn raw_line_at(rows: &[BodyRow], display_row: usize) -> usize {
    let mut next_raw = 0usize;
    for (display_index, row) in rows.iter().enumerate() {
        let current = match row {
            BodyRow::Line(raw) => {
                next_raw = raw + 1;
                *raw
            }
            BodyRow::Fold { hidden, .. } => {
                let first_hidden = next_raw;
                next_raw += hidden;
                first_hidden
            }
        };
        if display_index >= display_row {
            return current;
        }
    }
    next_raw
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use super::{BodyRow, build_display_rows, display_row_for_line, raw_line_at};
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
        assert_eq!(display_row_for_line(&rows, 3), 0);
        // Visible line 10 maps to its display row: fold + (10 - 7) + 1.
        assert_eq!(display_row_for_line(&rows, 10), 4);
        assert_eq!(raw_line_at(&rows, 4), 10);
        // Fold row re-anchors to its first hidden line.
        assert_eq!(raw_line_at(&rows, 0), 0);
    }
}

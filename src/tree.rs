//! File-tree sidebar rows and fuzzy go-to-file matching.
//!
//! Builds the directory-grouped sidebar ([`TreeRow`]s, collapsible) and the
//! fzf-style subsequence filter used by go-to-file, plus the scroll math that
//! keeps the current selection visible.

use crate::model::DiffFileView;

/// One display row of the file tree sidebar. Directory rows are headers for
/// the consecutive run of files sharing that parent directory (git emits
/// paths lexically sorted, so grouping consecutive parents is stable).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TreeRow {
    Directory { path: String },
    File { file_index: usize },
}

fn parent_directory(path: &str) -> String {
    match path.rsplit_once('/') {
        Some((parent, _)) => format!("{parent}/"),
        None => "/".to_string(),
    }
}

pub(crate) fn file_name(path: &str) -> &str {
    match path.rsplit_once('/') {
        Some((_, name)) => name,
        None => path,
    }
}

/// Case-insensitive subsequence match (fzf-style): every char of `needle`
/// appears in `haystack` in order.
pub(crate) fn fuzzy_matches(haystack: &str, needle: &str) -> bool {
    let mut haystack_chars = haystack.chars().flat_map(char::to_lowercase);
    needle
        .chars()
        .flat_map(char::to_lowercase)
        .all(|needle_char| haystack_chars.any(|haystack_char| haystack_char == needle_char))
}

/// Indexes of files whose path fuzzy-matches the filter, in diff order.
pub(crate) fn filtered_file_indexes(files: &[DiffFileView], filter: &str) -> Vec<usize> {
    files
        .iter()
        .enumerate()
        .filter(|(_, file)| fuzzy_matches(&file.descriptor.display_path, filter))
        .map(|(index, _)| index)
        .collect()
}

/// Like build_tree_rows_filtered, but files under a collapsed directory are
/// hidden (the directory header row remains as the toggle target).
pub(crate) fn build_tree_rows_collapsed(
    files: &[DiffFileView],
    filter: &str,
    collapsed_dirs: &std::collections::HashSet<String>,
) -> Vec<TreeRow> {
    let mut rows = Vec::new();
    let mut previous_parent: Option<String> = None;

    for file_index in filtered_file_indexes(files, filter) {
        let file = &files[file_index];
        let parent = parent_directory(&file.descriptor.display_path);
        if previous_parent.as_deref() != Some(parent.as_str()) {
            rows.push(TreeRow::Directory {
                path: parent.clone(),
            });
            previous_parent = Some(parent.clone());
        }
        if !collapsed_dirs.contains(&parent) {
            rows.push(TreeRow::File { file_index });
        }
    }

    rows
}

pub(crate) fn tree_row_for_file(rows: &[TreeRow], file_index: usize) -> Option<usize> {
    rows.iter()
        .position(|row| matches!(row, TreeRow::File { file_index: index } if *index == file_index))
}

/// Scroll offset that keeps the selected tree row roughly centered while
/// clamping to the top/bottom of the list. Pure so the renderer and the
/// mouse handler derive the same offset.
pub(crate) fn tree_scroll_for_selection(
    selected_row: usize,
    total_rows: usize,
    visible_rows: usize,
) -> usize {
    if total_rows <= visible_rows || visible_rows == 0 {
        return 0;
    }

    let max_scroll = total_rows - visible_rows;
    selected_row
        .saturating_sub(visible_rows / 2)
        .min(max_scroll)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{TreeRow, tree_row_for_file, tree_scroll_for_selection};

    fn build_tree_rows_filtered(
        files: &[crate::model::DiffFileView],
        filter: &str,
    ) -> Vec<TreeRow> {
        super::build_tree_rows_collapsed(files, filter, &std::collections::HashSet::new())
    }
    use crate::model::{DiffFileDescriptor, DiffFileView, FileContentSource};

    fn file_view(path: &str) -> DiffFileView {
        DiffFileView {
            descriptor: DiffFileDescriptor {
                raw_status: "M".to_string(),
                display_path: path.to_string(),
                base_path: Some(path.to_string()),
                head_path: Some(path.to_string()),
                base_source: FileContentSource::Commit,
                head_source: FileContentSource::Commit,
            },
            review_key: path.to_string(),
            left_lines: Vec::new(),
            right_lines: Vec::new(),
            left_language: None,
            right_language: None,
            left_deleted_line_indexes: HashSet::new(),
            right_added_line_indexes: HashSet::new(),
            left_max_content_length: 0,
            right_max_content_length: 0,
            unified_rows: Vec::new(),
            aligned_rows: Vec::new(),
            left_line_emphasis: std::collections::HashMap::new(),
            right_line_emphasis: std::collections::HashMap::new(),
        }
    }

    #[test]
    fn groups_consecutive_files_under_one_directory_header() {
        let files = vec![
            file_view("src/a.rs"),
            file_view("src/b.rs"),
            file_view("tests/c.rs"),
            file_view("README.md"),
        ];

        let rows = build_tree_rows_filtered(&files, "");

        assert_eq!(
            rows,
            vec![
                TreeRow::Directory {
                    path: "src/".to_string()
                },
                TreeRow::File { file_index: 0 },
                TreeRow::File { file_index: 1 },
                TreeRow::Directory {
                    path: "tests/".to_string()
                },
                TreeRow::File { file_index: 2 },
                TreeRow::Directory {
                    path: "/".to_string()
                },
                TreeRow::File { file_index: 3 },
            ]
        );
    }

    #[test]
    fn finds_tree_row_for_file_index() {
        let files = vec![file_view("src/a.rs"), file_view("src/b.rs")];
        let rows = build_tree_rows_filtered(&files, "");

        assert_eq!(tree_row_for_file(&rows, 1), Some(2));
        assert_eq!(tree_row_for_file(&rows, 9), None);
    }

    #[test]
    fn fuzzy_matches_subsequences_case_insensitively() {
        assert!(super::fuzzy_matches("src/app/Module.ts", "samt"));
        assert!(super::fuzzy_matches("src/app/Module.ts", "module"));
        assert!(!super::fuzzy_matches("src/app/Module.ts", "xyz"));
        assert!(super::fuzzy_matches("anything", ""));
    }

    #[test]
    fn filtered_tree_only_contains_matching_files() {
        let files = vec![
            file_view("src/alpha.rs"),
            file_view("src/beta.rs"),
            file_view("docs/alpha.md"),
        ];

        let rows = build_tree_rows_filtered(&files, "alpha");

        assert_eq!(
            rows,
            vec![
                TreeRow::Directory {
                    path: "src/".to_string()
                },
                TreeRow::File { file_index: 0 },
                TreeRow::Directory {
                    path: "docs/".to_string()
                },
                TreeRow::File { file_index: 2 },
            ]
        );
    }

    #[test]
    fn collapsed_directory_hides_its_files_but_keeps_the_header() {
        let files = vec![
            file_view("src/a.rs"),
            file_view("src/b.rs"),
            file_view("docs/c.md"),
        ];
        let collapsed: std::collections::HashSet<String> = ["src/".to_string()].into();

        let rows = super::build_tree_rows_collapsed(&files, "", &collapsed);

        assert_eq!(
            rows,
            vec![
                TreeRow::Directory {
                    path: "src/".to_string()
                },
                TreeRow::Directory {
                    path: "docs/".to_string()
                },
                TreeRow::File { file_index: 2 },
            ]
        );
    }

    #[test]
    fn tree_scroll_clamps_to_bounds() {
        assert_eq!(tree_scroll_for_selection(0, 10, 20), 0);
        assert_eq!(tree_scroll_for_selection(0, 20, 10), 0);
        assert_eq!(tree_scroll_for_selection(10, 20, 10), 5);
        assert_eq!(tree_scroll_for_selection(19, 20, 10), 10);
    }
}

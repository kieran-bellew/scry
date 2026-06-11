//! File-tree sidebar rows and fuzzy go-to-file matching.
//!
//! Builds the directory-grouped sidebar ([`TreeRow`]s, collapsible) and the
//! nucleo-scored fuzzy filter used by go-to-file, plus the scroll math that
//! keeps the current selection visible.
//!
//! Go-to-file matching uses [`nucleo_matcher`] (helix's MIT fuzzy matcher) for
//! relevance ranking: a prefix or word-boundary match outranks a scattered
//! deep-path match, and consecutive runs beat gaps. When a filter is active the
//! sidebar renders the matches as a single flat, score-ranked list (no
//! directory grouping) so ranking is not interleaved by directory headers; when
//! the filter is empty the normal grouped tree is shown.

use std::cell::RefCell;

use nucleo_matcher::pattern::{Atom, AtomKind, CaseMatching, Normalization};
use nucleo_matcher::{Config, Matcher, Utf32Str};

use crate::model::DiffFileView;

thread_local! {
    /// Reused matcher + scratch buffers. `nucleo_matcher::Matcher` owns sizable
    /// scratch allocations and is meant to be reused across matches, so we keep
    /// one per thread rather than allocating per query. Path-aware bonuses
    /// (`/` and `:` as boundaries) are enabled via `Config::match_paths`.
    static MATCHER: RefCell<Matcher> = RefCell::new(Matcher::new(Config::DEFAULT.match_paths()));
}

/// One go-to-file match: the file's index plus the haystack char positions that
/// matched the query, in ascending order. `indices` is empty for an empty
/// filter (every file matches, nothing to highlight).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FileMatch {
    pub(crate) file_index: usize,
    /// Char (not byte) offsets into the file's display path that matched.
    pub(crate) indices: Vec<u32>,
}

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

/// Nucleo fuzzy-score `needle` against `haystack`, returning the relevance
/// score (higher is better) and the haystack char offsets that matched.
/// `None` when the needle is not a fuzzy subsequence of the haystack.
///
/// Smart case: a lowercase query is case-insensitive; an uppercased char in the
/// query forces a case-sensitive match for that char. A blank needle is treated
/// as "no constraint" — it matches with score 0 and no indices, so the caller
/// keeps every file.
pub(crate) fn fuzzy_match(haystack: &str, needle: &str) -> Option<(u16, Vec<u32>)> {
    let atom = Atom::new(
        needle,
        CaseMatching::Smart,
        Normalization::Smart,
        AtomKind::Fuzzy,
        // Don't pre-split on whitespace: a go-to-file query is a single path
        // fragment, so spaces (rare) are matched literally rather than treated
        // as separate atoms whose indices we'd have to merge.
        false,
    );
    if atom.needle_text().is_empty() {
        return Some((0, Vec::new()));
    }

    MATCHER.with_borrow_mut(|matcher| {
        let mut haystack_buf = Vec::new();
        let haystack_utf32 = Utf32Str::new(haystack, &mut haystack_buf);
        let mut indices = Vec::new();
        atom.indices(haystack_utf32, matcher, &mut indices)
            .map(|score| {
                indices.sort_unstable();
                indices.dedup();
                (score, indices)
            })
    })
}

/// Go-to-file matches ranked by relevance: highest nucleo score first, then —
/// for stable, deterministic ordering on ties — shortest display path, then
/// original diff order. An empty filter returns every file in diff order
/// (score 0, no indices).
pub(crate) fn filtered_file_matches(files: &[DiffFileView], filter: &str) -> Vec<FileMatch> {
    // Empty filter: every file in diff order, no scoring/reordering. Diff order
    // is what the directory-grouped tree relies on (git emits paths lexically,
    // so consecutive parents group cleanly).
    if filter.is_empty() {
        return (0..files.len())
            .map(|file_index| FileMatch {
                file_index,
                indices: Vec::new(),
            })
            .collect();
    }

    let mut scored: Vec<(u16, usize, FileMatch)> = files
        .iter()
        .enumerate()
        .filter_map(|(index, file)| {
            let path = &file.descriptor.display_path;
            fuzzy_match(path, filter).map(|(score, indices)| {
                (
                    score,
                    path.chars().count(),
                    FileMatch {
                        file_index: index,
                        indices,
                    },
                )
            })
        })
        .collect();

    // Descending score; ascending path length then original index as a stable
    // tie-break. `sort_by` is stable, so equal keys keep diff order.
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(a.1.cmp(&b.1))
            .then(a.2.file_index.cmp(&b.2.file_index))
    });

    scored.into_iter().map(|(_, _, m)| m).collect()
}

/// Indexes of files whose path fuzzy-matches the filter, ranked by score (see
/// [`filtered_file_matches`]). The go-to-file overlay indexes its `selected`
/// cursor into this list, so the order must match the rendered flat tree.
pub(crate) fn filtered_file_indexes(files: &[DiffFileView], filter: &str) -> Vec<usize> {
    filtered_file_matches(files, filter)
        .into_iter()
        .map(|m| m.file_index)
        .collect()
}

/// Build the sidebar rows.
///
/// - **Filter inactive** (empty): the normal directory-grouped tree. Files are
///   grouped under a [`TreeRow::Directory`] header for each consecutive run of
///   files sharing a parent; a collapsed directory hides its files but keeps
///   the header as the toggle target.
/// - **Filter active** (go-to-file): a single flat, score-ranked list of
///   [`TreeRow::File`] rows (no directory headers). Score ranking interleaves
///   directories, so grouping would be misleading; the flat order matches
///   [`filtered_file_indexes`] exactly, so the overlay's `selected` cursor maps
///   straight onto a tree row via [`tree_row_for_file`]. `collapsed_dirs` is
///   ignored while filtering — there are no headers to collapse.
pub(crate) fn build_tree_rows_collapsed(
    files: &[DiffFileView],
    filter: &str,
    collapsed_dirs: &std::collections::HashSet<String>,
) -> Vec<TreeRow> {
    // Active filter: flat, score-ranked file list, no directory grouping.
    if !filter.is_empty() {
        return filtered_file_indexes(files, filter)
            .into_iter()
            .map(|file_index| TreeRow::File { file_index })
            .collect();
    }

    // Inactive filter: directory-grouped tree.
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

    use super::{
        TreeRow, filtered_file_indexes, filtered_file_matches, fuzzy_match, tree_row_for_file,
        tree_scroll_for_selection,
    };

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
    fn fuzzy_match_accepts_subsequences_and_rejects_non_matches() {
        assert!(fuzzy_match("src/app/Module.ts", "samt").is_some());
        assert!(fuzzy_match("src/app/Module.ts", "module").is_some());
        assert!(fuzzy_match("src/app/Module.ts", "xyz").is_none());
        // Blank needle is "no constraint": matches with no highlighted indices.
        assert_eq!(fuzzy_match("anything", ""), Some((0, Vec::new())));
    }

    #[test]
    fn fuzzy_match_returns_matched_char_indices() {
        // "Mod" matches the M, o, d of "Module" at the tail of the path.
        let path = "src/app/Module.ts";
        let (_score, indices) = fuzzy_match(path, "Mod").expect("should match");
        let chars: Vec<char> = path.chars().collect();
        let matched: String = indices.iter().map(|&i| chars[i as usize]).collect();
        assert_eq!(matched, "Mod");
    }

    #[test]
    fn ranking_prefers_prefix_over_deep_path_match() {
        // Both contain the subsequence "app", but the prefix/word-boundary hit
        // in "app/main.rs" must outrank the scattered deep-path match.
        let files = vec![
            file_view("src/components/widgets/snapshot/processor.rs"),
            file_view("app/main.rs"),
        ];

        let ranked = filtered_file_indexes(&files, "app");

        assert_eq!(
            ranked.first().copied(),
            Some(1),
            "prefix match should rank first"
        );
    }

    #[test]
    fn ranking_prefers_consecutive_run_over_scattered() {
        // "model" is a consecutive run in model.rs; in m.o.d.e.l it is scattered.
        let files = vec![
            file_view("src/m/o/d/e/l/something.rs"),
            file_view("src/model.rs"),
        ];

        let ranked = filtered_file_indexes(&files, "model");

        assert_eq!(
            ranked.first().copied(),
            Some(1),
            "consecutive run should rank above scattered match"
        );
    }

    #[test]
    fn smart_case_uppercase_query_is_case_sensitive() {
        // Lowercase query matches both casings (smart-case ignores case).
        assert!(fuzzy_match("src/Module.ts", "module").is_some());
        assert!(fuzzy_match("src/module.ts", "module").is_some());
        // An uppercase char forces a case-sensitive match for that char.
        assert!(fuzzy_match("src/Module.ts", "Module").is_some());
        assert!(fuzzy_match("src/module.ts", "Module").is_none());
    }

    #[test]
    fn filtered_matches_carry_indices_and_are_ranked() {
        let files = vec![
            file_view("src/alpha.rs"),
            file_view("src/beta.rs"),
            file_view("docs/alpha.md"),
        ];

        let matches = filtered_file_matches(&files, "alpha");
        let indexes: Vec<usize> = matches.iter().map(|m| m.file_index).collect();

        // Only the two "alpha" files, ranked; beta is excluded.
        assert_eq!(indexes.len(), 2);
        assert!(indexes.contains(&0) && indexes.contains(&2));
        // Each match exposes the highlighted char positions.
        for m in &matches {
            assert!(
                !m.indices.is_empty(),
                "match must carry highlight indices: {m:?}"
            );
        }
    }

    #[test]
    fn active_filter_renders_flat_score_ranked_list_without_headers() {
        let files = vec![
            file_view("src/alpha.rs"),
            file_view("src/beta.rs"),
            file_view("docs/alpha.md"),
        ];

        let rows = build_tree_rows_filtered(&files, "alpha");

        // No directory headers while filtering — a flat ranked file list.
        assert!(
            rows.iter().all(|r| matches!(r, TreeRow::File { .. })),
            "filtered rows must be flat files only: {rows:?}"
        );
        // Order matches filtered_file_indexes so the goto `selected` cursor maps
        // straight onto a tree row.
        let want: Vec<TreeRow> = filtered_file_indexes(&files, "alpha")
            .into_iter()
            .map(|file_index| TreeRow::File { file_index })
            .collect();
        assert_eq!(rows, want);
    }

    #[test]
    fn flat_filtered_rows_keep_goto_selection_mapping() {
        let files = vec![
            file_view("src/alpha.rs"),
            file_view("src/beta.rs"),
            file_view("docs/alpha.md"),
        ];

        let rows = build_tree_rows_filtered(&files, "alpha");
        let ranked = filtered_file_indexes(&files, "alpha");

        // The Nth filtered match (overlay `selected`) maps to row N of the flat
        // list — no header offset to account for.
        for (selected, &file_index) in ranked.iter().enumerate() {
            assert_eq!(tree_row_for_file(&rows, file_index), Some(selected));
        }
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

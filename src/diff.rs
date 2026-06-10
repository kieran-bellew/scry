//! Builds the [`crate::model::DiffFileView`] set from a resolved comparison.
//!
//! Discovers changed-file descriptors (`git diff --name-status`, rename-aware),
//! then for every file builds the unified rows, the row-aligned side-by-side
//! rows, and word-level emphasis ranges (Histogram char-diff via `similar`). Git
//! work is batched — one `git diff --unified=0` for all add/delete line numbers
//! and one `git cat-file --batch` for all blobs — and the per-file view
//! construction runs in parallel with rayon.

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::Result;
use regex::Regex;
use std::sync::LazyLock;

use crate::{
    git::{run_git, run_git_text},
    model::{
        DiffFileDescriptor, DiffFileView, FileContentSource, FileLineHighlights, HunkSpan,
        ResolvedComparison, UnifiedRow, UnifiedRowKind,
    },
    review::compute_review_key,
    syntax::syntax_set,
    text::get_max_normalized_line_width,
};

const MISSING_LEFT: &str = "<file does not exist in base revision>";
const MISSING_RIGHT: &str = "<file does not exist in target revision>";
const BINARY_PLACEHOLDER: &str = "<binary file preview not available>";
const DOTENV_SYNTAX_NAME: &str = "Dotenv (scry)";

static HUNK_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")
        .expect("hunk header regex should be valid")
});

fn split_null_terminated(raw_output: &[u8]) -> Vec<String> {
    raw_output
        .split(|byte| *byte == b'\0')
        .filter(|chunk| !chunk.is_empty())
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect()
}

fn parse_diff_name_status_output(
    raw_output: &[u8],
    base_source: FileContentSource,
    head_source: FileContentSource,
) -> Vec<DiffFileDescriptor> {
    if raw_output.is_empty() {
        return Vec::new();
    }

    let tokens = split_null_terminated(raw_output);
    let mut files = Vec::new();
    let mut index = 0;

    while index < tokens.len() {
        let status_token = match tokens.get(index) {
            Some(value) => value,
            None => break,
        };
        index += 1;

        let status_code = status_token.chars().next().unwrap_or_default();
        if status_code == 'R' || status_code == 'C' {
            let old_path = match tokens.get(index) {
                Some(value) => value,
                None => break,
            };
            let new_path = match tokens.get(index + 1) {
                Some(value) => value,
                None => break,
            };
            index += 2;

            if old_path.is_empty() || new_path.is_empty() {
                continue;
            }

            files.push(DiffFileDescriptor {
                raw_status: status_token.clone(),
                display_path: format!("{old_path} -> {new_path}"),
                base_path: Some(old_path.clone()),
                head_path: Some(new_path.clone()),
                base_source,
                head_source,
            });
            continue;
        }

        let path_value = match tokens.get(index) {
            Some(value) => value,
            None => break,
        };
        index += 1;

        if path_value.is_empty() {
            continue;
        }

        match status_code {
            'A' => files.push(DiffFileDescriptor {
                raw_status: status_token.clone(),
                display_path: path_value.clone(),
                base_path: None,
                head_path: Some(path_value.clone()),
                base_source: FileContentSource::Missing,
                head_source,
            }),
            'D' => files.push(DiffFileDescriptor {
                raw_status: status_token.clone(),
                display_path: path_value.clone(),
                base_path: Some(path_value.clone()),
                head_path: None,
                base_source,
                head_source: FileContentSource::Missing,
            }),
            _ => files.push(DiffFileDescriptor {
                raw_status: status_token.clone(),
                display_path: path_value.clone(),
                base_path: Some(path_value.clone()),
                head_path: Some(path_value.clone()),
                base_source,
                head_source,
            }),
        }
    }

    files
}

fn parse_null_separated_list(raw_output: &[u8]) -> Vec<String> {
    split_null_terminated(raw_output)
}

/// Append the comparison's pathspec to a built `git` arg list, prefixed by the
/// `--` separator so git treats the trailing tokens as paths, not revisions.
/// No-op when the comparison carries no pathspec.
fn append_pathspec(args: &mut Vec<String>, comparison: &ResolvedComparison) {
    if comparison.pathspec.is_empty() {
        return;
    }
    args.push("--".to_string());
    args.extend(comparison.pathspec.iter().cloned());
}

pub(crate) fn get_diff_file_descriptors(
    repo_root: &Path,
    comparison: &ResolvedComparison,
) -> Result<Vec<DiffFileDescriptor>> {
    if comparison.includes_uncommitted {
        let mut tracked_args = vec![
            "diff".to_string(),
            "--name-status".to_string(),
            "--find-renames".to_string(),
            "-z".to_string(),
            comparison.base_commit.clone(),
        ];
        append_pathspec(&mut tracked_args, comparison);
        let tracked_output = run_git(tracked_args, repo_root)?;

        let mut descriptors = parse_diff_name_status_output(
            &tracked_output,
            FileContentSource::Commit,
            FileContentSource::WorkingTree,
        );

        let mut seen_paths: HashSet<String> = descriptors
            .iter()
            .filter_map(|descriptor| {
                descriptor
                    .head_path
                    .clone()
                    .or_else(|| descriptor.base_path.clone())
            })
            .collect();

        let mut untracked_args = vec![
            "ls-files".to_string(),
            "--others".to_string(),
            "--exclude-standard".to_string(),
            "-z".to_string(),
        ];
        append_pathspec(&mut untracked_args, comparison);
        let untracked_output = run_git(untracked_args, repo_root)?;
        let untracked_paths = parse_null_separated_list(&untracked_output);

        for untracked_path in untracked_paths {
            if seen_paths.contains(&untracked_path) {
                continue;
            }

            descriptors.push(DiffFileDescriptor {
                raw_status: "??".to_string(),
                display_path: untracked_path.clone(),
                base_path: None,
                head_path: Some(untracked_path.clone()),
                base_source: FileContentSource::Missing,
                head_source: FileContentSource::WorkingTree,
            });
            seen_paths.insert(untracked_path);
        }

        return Ok(descriptors);
    }

    let mut committed_args = vec![
        "diff".to_string(),
        "--name-status".to_string(),
        "--find-renames".to_string(),
        "-z".to_string(),
        format!("{}..{}", comparison.base_commit, comparison.head_commit),
    ];
    append_pathspec(&mut committed_args, comparison);
    let committed_output = run_git(committed_args, repo_root)?;

    Ok(parse_diff_name_status_output(
        &committed_output,
        FileContentSource::Commit,
        FileContentSource::Commit,
    ))
}

fn create_empty_line_highlights() -> FileLineHighlights {
    FileLineHighlights {
        hunks: Vec::new(),
        left_deleted_line_indexes: HashSet::new(),
        right_added_line_indexes: HashSet::new(),
    }
}

fn create_range_line_indexes(line_count: usize) -> HashSet<usize> {
    (0..line_count).collect()
}

fn parse_hunk_count(value: Option<&str>) -> usize {
    match value {
        None => 1,
        Some(raw) => raw.parse::<usize>().unwrap_or(0),
    }
}

fn parse_line_highlights_from_patch(diff_output: &str) -> FileLineHighlights {
    let mut highlights = create_empty_line_highlights();

    for line in diff_output.lines() {
        let Some(captures) = HUNK_HEADER_RE.captures(line) else {
            continue;
        };

        let old_start = captures
            .get(1)
            .and_then(|value| value.as_str().parse::<usize>().ok());
        let old_count = parse_hunk_count(captures.get(2).map(|value| value.as_str()));
        let new_start = captures
            .get(3)
            .and_then(|value| value.as_str().parse::<usize>().ok());
        let new_count = parse_hunk_count(captures.get(4).map(|value| value.as_str()));

        if let (Some(old_start), Some(new_start)) = (old_start, new_start) {
            highlights.hunks.push(HunkSpan {
                old_start,
                old_count,
                new_start,
                new_count,
            });
        }

        if let Some(start) = old_start {
            let start_index = start.saturating_sub(1);
            for offset in 0..old_count {
                highlights
                    .left_deleted_line_indexes
                    .insert(start_index.saturating_add(offset));
            }
        }

        if let Some(start) = new_start {
            let start_index = start.saturating_sub(1);
            for offset in 0..new_count {
                highlights
                    .right_added_line_indexes
                    .insert(start_index.saturating_add(offset));
            }
        }
    }

    highlights
}

/// Undo git's C-style path quoting (`"a/sp\303\244cial"`). Paths without
/// surrounding double quotes are returned unchanged; git only quotes paths
/// containing special bytes (quotes, control chars, non-ASCII) — plain
/// spaces are emitted verbatim.
fn unquote_c_style_path(raw: &str) -> String {
    let Some(inner) = raw
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
    else {
        return raw.to_string();
    };

    let bytes = inner.as_bytes();
    let mut result: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte != b'\\' {
            result.push(byte);
            index += 1;
            continue;
        }

        index += 1;
        let Some(escape) = bytes.get(index) else {
            break;
        };
        match escape {
            b'n' => {
                result.push(b'\n');
                index += 1;
            }
            b't' => {
                result.push(b'\t');
                index += 1;
            }
            b'r' => {
                result.push(b'\r');
                index += 1;
            }
            b'0'..=b'7' => {
                let mut value = 0u32;
                let mut digits = 0;
                while digits < 3
                    && let Some(digit @ b'0'..=b'7') = bytes.get(index)
                {
                    value = value * 8 + u32::from(digit - b'0');
                    index += 1;
                    digits += 1;
                }
                result.push(value as u8);
            }
            other => {
                result.push(*other);
                index += 1;
            }
        }
    }

    String::from_utf8_lossy(&result).into_owned()
}

fn strip_diff_path_prefix(path: String, prefix: &str) -> String {
    path.strip_prefix(prefix)
        .map(ToOwned::to_owned)
        .unwrap_or(path)
}

/// Pull the head-side path out of one `diff --git` section's header lines
/// (everything before the first hunk). Prefers `+++ b/<path>`; falls back to
/// `rename to <path>` for pure renames (no `+++` line) and `--- a/<path>`
/// for deletions (`+++ /dev/null`).
fn extract_section_path(header_lines: &[&str]) -> Option<String> {
    let mut base_path: Option<String> = None;
    let mut rename_to_path: Option<String> = None;

    for line in header_lines {
        if let Some(value) = line.strip_prefix("+++ ") {
            // Git appends a trailing tab after paths containing spaces.
            let value = value.strip_suffix('\t').unwrap_or(value);
            if value != "/dev/null" {
                return Some(strip_diff_path_prefix(unquote_c_style_path(value), "b/"));
            }
        } else if let Some(value) = line.strip_prefix("--- ") {
            let value = value.strip_suffix('\t').unwrap_or(value);
            if value != "/dev/null" {
                base_path = Some(strip_diff_path_prefix(unquote_c_style_path(value), "a/"));
            }
        } else if let Some(value) = line.strip_prefix("rename to ") {
            rename_to_path = Some(unquote_c_style_path(value));
        }
    }

    rename_to_path.or(base_path)
}

fn ingest_diff_section(
    section_lines: &[&str],
    highlights_by_path: &mut HashMap<String, FileLineHighlights>,
) {
    if section_lines.is_empty() {
        return;
    }

    let header_end = section_lines
        .iter()
        .position(|line| line.starts_with("@@ "))
        .unwrap_or(section_lines.len());
    let Some(path) = extract_section_path(&section_lines[..header_end]) else {
        return;
    };

    let section_text = section_lines.join("\n");
    highlights_by_path.insert(path, parse_line_highlights_from_patch(&section_text));
}

/// Split the output of one repo-wide `git diff --unified=0` into per-file
/// line highlights, keyed by head-side path (base-side path for deletions).
fn split_batch_diff_output(diff_output: &str) -> HashMap<String, FileLineHighlights> {
    let mut highlights_by_path = HashMap::new();
    let mut current_section: Vec<&str> = Vec::new();

    for line in diff_output.lines() {
        if line.starts_with("diff --git ") && !current_section.is_empty() {
            ingest_diff_section(&current_section, &mut highlights_by_path);
            current_section.clear();
        }
        current_section.push(line);
    }
    ingest_diff_section(&current_section, &mut highlights_by_path);

    highlights_by_path
}

/// Run ONE `git diff --unified=0` covering every file in the comparison and
/// return per-file highlights. Replaces the previous per-file diff spawn.
fn batch_line_highlights(
    repo_root: &Path,
    comparison: &ResolvedComparison,
    descriptors: &[DiffFileDescriptor],
) -> HashMap<String, FileLineHighlights> {
    let any_file_needs_diff = descriptors.iter().any(|descriptor| {
        descriptor.base_source != FileContentSource::Missing
            && descriptor.head_source != FileContentSource::Missing
            && descriptor.base_path.is_some()
            && descriptor.head_path.is_some()
    });
    if !any_file_needs_diff {
        return HashMap::new();
    }

    let mut diff_args: Vec<String> = vec![
        "diff".to_string(),
        "--no-color".to_string(),
        "--unified=0".to_string(),
    ];

    if comparison.includes_uncommitted {
        diff_args.push(comparison.base_commit.clone());
    } else {
        diff_args.push("--find-renames".to_string());
        diff_args.push(format!(
            "{}..{}",
            comparison.base_commit, comparison.head_commit
        ));
    }
    diff_args.push("--".to_string());
    // The `--` separator is already pushed above; append paths after it so the
    // batched highlight diff is scoped to the same pathspec as the file list.
    diff_args.extend(comparison.pathspec.iter().cloned());

    match run_git_text(diff_args, repo_root) {
        Ok(diff_output) => split_batch_diff_output(&diff_output),
        Err(_) => HashMap::new(),
    }
}

fn highlights_for_descriptor(
    descriptor: &DiffFileDescriptor,
    highlights_by_path: &HashMap<String, FileLineHighlights>,
    left_line_count: usize,
    right_line_count: usize,
) -> FileLineHighlights {
    if descriptor.base_source == FileContentSource::Missing {
        return FileLineHighlights {
            left_deleted_line_indexes: HashSet::new(),
            right_added_line_indexes: create_range_line_indexes(right_line_count),
            hunks: Vec::new(),
        };
    }

    if descriptor.head_source == FileContentSource::Missing {
        return FileLineHighlights {
            left_deleted_line_indexes: create_range_line_indexes(left_line_count),
            right_added_line_indexes: HashSet::new(),
            hunks: Vec::new(),
        };
    }

    let Some(head_path) = descriptor.head_path.as_deref() else {
        return create_empty_line_highlights();
    };

    // Absent from the batch map means the file produced no patch section
    // (e.g. a pure rename) — same empty highlights as the per-file path.
    highlights_by_path
        .get(head_path)
        .cloned()
        .unwrap_or_else(create_empty_line_highlights)
}

fn is_binary_content(content: &[u8]) -> bool {
    let sample_size = content.len().min(8192);
    content[..sample_size].contains(&0)
}

fn split_into_lines(content: &str) -> Vec<String> {
    let normalized = content.replace("\r\n", "\n");

    if normalized.is_empty() {
        return vec![String::new()];
    }

    let mut lines: Vec<String> = normalized.split('\n').map(ToOwned::to_owned).collect();
    if lines.len() > 1 && lines.last().is_some_and(|last| last.is_empty()) {
        let _ = lines.pop();
    }

    if lines.is_empty() {
        vec![String::new()]
    } else {
        lines
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum BlobContent {
    Found(Vec<u8>),
    Missing,
}

/// Parse the stdout of `git cat-file --batch`: one response per request, in
/// request order. Found objects are `<sha> <type> <size>\n<body>\n`; unknown
/// specs are `<spec> missing\n`. Short output pads with Missing so callers
/// always get `expected_count` responses.
fn parse_cat_file_batch_output(raw_output: &[u8], expected_count: usize) -> Vec<BlobContent> {
    let mut responses = Vec::with_capacity(expected_count);
    let mut cursor = 0usize;

    while responses.len() < expected_count && cursor < raw_output.len() {
        let Some(newline_offset) = raw_output[cursor..].iter().position(|byte| *byte == b'\n')
        else {
            break;
        };
        let header = String::from_utf8_lossy(&raw_output[cursor..cursor + newline_offset]);
        cursor += newline_offset + 1;

        // Found headers are `<sha> <type> <size>`; error headers end in a
        // word (`missing`, `ambiguous`), so a numeric last token is decisive.
        let last_token = header.rsplit(' ').next().unwrap_or_default();
        let Ok(size) = last_token.parse::<usize>() else {
            responses.push(BlobContent::Missing);
            continue;
        };

        let body_end = cursor + size;
        if body_end > raw_output.len() {
            responses.push(BlobContent::Missing);
            break;
        }
        responses.push(BlobContent::Found(raw_output[cursor..body_end].to_vec()));
        cursor = (body_end + 1).min(raw_output.len()); // skip the trailing newline
    }

    while responses.len() < expected_count {
        responses.push(BlobContent::Missing);
    }

    responses
}

/// Fetch every `<commit>:<path>` blob through ONE `git cat-file --batch`
/// child process. Replaces the previous one-`git show`-per-side spawns.
/// Requests are newline-delimited, so paths containing newlines cannot be
/// requested this way (git quotes them in diff output anyway); any spawn or
/// pipe failure degrades to Missing entries, which render as placeholders.
fn batch_read_blobs(repo_root: &Path, specs: &[String]) -> HashMap<String, BlobContent> {
    if specs.is_empty() {
        return HashMap::new();
    }

    let missing_for_all = || -> HashMap<String, BlobContent> {
        specs
            .iter()
            .map(|spec| (spec.clone(), BlobContent::Missing))
            .collect()
    };

    let mut child = match Command::new("git")
        .args(["cat-file", "--batch"])
        .current_dir(repo_root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return missing_for_all(),
    };

    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return missing_for_all();
    };

    let mut request_payload = String::new();
    for spec in specs {
        request_payload.push_str(spec);
        request_payload.push('\n');
    }

    // Write requests on a separate thread while draining stdout here, so a
    // large response can never deadlock against a full stdin pipe buffer.
    let writer_thread = std::thread::spawn(move || {
        let _ = stdin.write_all(request_payload.as_bytes());
        // Dropping stdin sends EOF, letting cat-file exit after responding.
    });

    let mut raw_output = Vec::new();
    if let Some(mut stdout) = child.stdout.take() {
        let _ = stdout.read_to_end(&mut raw_output);
    }
    let _ = writer_thread.join();
    let _ = child.wait();

    let responses = parse_cat_file_batch_output(&raw_output, specs.len());
    specs.iter().cloned().zip(responses).collect()
}

/// Every blob the file views will need: base/head sides whose content source
/// is a commit. Working-tree and missing sides are excluded (fs reads and
/// placeholders respectively). Deduplicated, request order preserved.
fn collect_blob_specs(
    comparison: &ResolvedComparison,
    descriptors: &[DiffFileDescriptor],
) -> Vec<String> {
    let mut specs = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for descriptor in descriptors {
        if descriptor.base_source == FileContentSource::Commit
            && let Some(path) = descriptor.base_path.as_deref()
        {
            let spec = format!("{}:{}", comparison.base_commit, path);
            if seen.insert(spec.clone()) {
                specs.push(spec);
            }
        }
        if descriptor.head_source == FileContentSource::Commit
            && let Some(path) = descriptor.head_path.as_deref()
        {
            let spec = format!("{}:{}", comparison.head_commit, path);
            if seen.insert(spec.clone()) {
                specs.push(spec);
            }
        }
    }

    specs
}

fn lines_for_commit_blob(blob_contents: &HashMap<String, BlobContent>, spec: &str) -> Vec<String> {
    match blob_contents.get(spec) {
        Some(BlobContent::Found(bytes)) => {
            if is_binary_content(bytes) {
                return vec![BINARY_PLACEHOLDER.to_string()];
            }

            split_into_lines(&String::from_utf8_lossy(bytes))
        }
        Some(BlobContent::Missing) | None => {
            vec![format!("<unable to load file: {spec} not found>")]
        }
    }
}

fn read_lines_at_working_tree(repo_root: &Path, file_path: &str) -> Vec<String> {
    let absolute_path = repo_root.join(file_path);
    match fs::read(&absolute_path) {
        Ok(buffer) => {
            if is_binary_content(&buffer) {
                return vec![BINARY_PLACEHOLDER.to_string()];
            }

            split_into_lines(&String::from_utf8_lossy(&buffer))
        }
        Err(error) => vec![format!("<unable to load file: {error}>")],
    }
}

fn is_dotenv_file_name(file_name_lower: &str) -> bool {
    file_name_lower == ".env" || file_name_lower.starts_with(".env.")
}

fn detect_syntax_name(file_path: Option<&str>, lines: &[String]) -> Option<String> {
    let syntaxes = syntax_set();

    if let Some(file_path) = file_path {
        let path = PathBuf::from(file_path);

        if let Some(file_name) = path.file_name().and_then(|name| name.to_str()) {
            let file_name_lower = file_name.to_ascii_lowercase();

            if is_dotenv_file_name(&file_name_lower)
                && let Some(syntax) = syntaxes
                    .find_syntax_by_name(DOTENV_SYNTAX_NAME)
                    .or_else(|| syntaxes.find_syntax_by_token("dotenv"))
                    .or_else(|| syntaxes.find_syntax_by_extension("env"))
            {
                return Some(syntax.name.clone());
            }

            if let Some(syntax) = syntaxes.find_syntax_by_token(file_name) {
                return Some(syntax.name.clone());
            }

            if let Some(syntax) = syntaxes.find_syntax_by_token(&file_name_lower) {
                return Some(syntax.name.clone());
            }

            if path.extension().is_none() {
                if let Some(syntax) = syntaxes.find_syntax_by_extension(file_name) {
                    return Some(syntax.name.clone());
                }

                if let Some(syntax) = syntaxes.find_syntax_by_extension(&file_name_lower) {
                    return Some(syntax.name.clone());
                }
            }
        }

        if let Some(extension) = path.extension().and_then(|ext| ext.to_str()) {
            if let Some(syntax) = syntaxes.find_syntax_by_extension(extension) {
                return Some(syntax.name.clone());
            }

            let extension_lower = extension.to_ascii_lowercase();
            if let Some(syntax) = syntaxes.find_syntax_by_extension(&extension_lower) {
                return Some(syntax.name.clone());
            }
        }
    }

    let first_line = lines
        .iter()
        .find(|line| !line.trim().is_empty())
        .or_else(|| lines.first())?;

    syntaxes
        .find_syntax_by_first_line(first_line)
        .map(|syntax| syntax.name.clone())
}

/// Interleave base and head lines into unified display rows using the
/// zero-context hunk spans. Lines outside hunks pair up as context; hunk
/// lines emit deletions (base) followed by additions (head). Leftover lines
/// after a malformed/missing hunk list degrade to plain deletions/additions
/// rather than panicking.
pub(crate) fn build_unified_rows(
    left_line_count: usize,
    right_line_count: usize,
    hunks: &[HunkSpan],
) -> Vec<UnifiedRow> {
    let mut rows = Vec::new();
    let mut left_index = 0usize;
    let mut right_index = 0usize;

    for hunk in hunks {
        let old_anchor = hunk.old_anchor();

        while left_index < old_anchor
            && left_index < left_line_count
            && right_index < right_line_count
        {
            rows.push(UnifiedRow {
                kind: UnifiedRowKind::Context,
                left_index: Some(left_index),
                right_index: Some(right_index),
            });
            left_index += 1;
            right_index += 1;
        }

        for _ in 0..hunk.old_count {
            if left_index >= left_line_count {
                break;
            }
            rows.push(UnifiedRow {
                kind: UnifiedRowKind::Deleted,
                left_index: Some(left_index),
                right_index: None,
            });
            left_index += 1;
        }

        for _ in 0..hunk.new_count {
            if right_index >= right_line_count {
                break;
            }
            rows.push(UnifiedRow {
                kind: UnifiedRowKind::Added,
                left_index: None,
                right_index: Some(right_index),
            });
            right_index += 1;
        }
    }

    while left_index < left_line_count && right_index < right_line_count {
        rows.push(UnifiedRow {
            kind: UnifiedRowKind::Context,
            left_index: Some(left_index),
            right_index: Some(right_index),
        });
        left_index += 1;
        right_index += 1;
    }
    while left_index < left_line_count {
        rows.push(UnifiedRow {
            kind: UnifiedRowKind::Deleted,
            left_index: Some(left_index),
            right_index: None,
        });
        left_index += 1;
    }
    while right_index < right_line_count {
        rows.push(UnifiedRow {
            kind: UnifiedRowKind::Added,
            left_index: None,
            right_index: Some(right_index),
        });
        right_index += 1;
    }

    rows
}

/// Changed-char ranges of a modified line pair via character-level diff
/// (Histogram, from the `similar` crate): each differing span is emphasized on
/// its side, so two separated edits highlight two spans instead of
/// everything between them. Returns None when the lines are identical or so
/// different that emphasis would cover most of both (the whole-line tint
/// carries the signal better).
///
/// Histogram anchors on low-frequency characters, which keeps emphasis stable
/// on lines dense with repeated punctuation (braces, commas, blank tokens)
/// where Myers can wander. It is never worse than Myers on single-line pairs
/// and short-circuits faster on lines with many repeated chars — relevant
/// because this runs once per modified line in the rayon-parallel build.
type LineEmphasisRanges = (Vec<(usize, usize)>, Vec<(usize, usize)>);

pub(crate) fn compute_line_emphasis(old_line: &str, new_line: &str) -> Option<LineEmphasisRanges> {
    if old_line == new_line {
        return None;
    }

    let diff = similar::TextDiff::configure()
        .algorithm(similar::Algorithm::Histogram)
        .diff_chars(old_line, new_line);
    let mut old_ranges: Vec<(usize, usize)> = Vec::new();
    let mut new_ranges: Vec<(usize, usize)> = Vec::new();
    let mut old_changed = 0usize;
    let mut new_changed = 0usize;

    for op in diff.ops() {
        match op.tag() {
            similar::DiffTag::Delete | similar::DiffTag::Replace => {
                let range = op.old_range();
                if !range.is_empty() {
                    old_changed += range.len();
                    push_merged(&mut old_ranges, (range.start, range.end));
                }
            }
            _ => {}
        }
        match op.tag() {
            similar::DiffTag::Insert | similar::DiffTag::Replace => {
                let range = op.new_range();
                if !range.is_empty() {
                    new_changed += range.len();
                    push_merged(&mut new_ranges, (range.start, range.end));
                }
            }
            _ => {}
        }
    }

    if old_ranges.is_empty() && new_ranges.is_empty() {
        return None;
    }

    // Mostly-rewritten lines: emphasis over everything says nothing.
    let old_len = old_line.chars().count().max(1);
    let new_len = new_line.chars().count().max(1);
    if old_changed * 100 / old_len > 70 && new_changed * 100 / new_len > 70 {
        return None;
    }

    Some((old_ranges, new_ranges))
}

/// Append a range, merging with the previous one when adjacent or separated
/// by a single unchanged char (reduces flicker on dense edits).
fn push_merged(ranges: &mut Vec<(usize, usize)>, range: (usize, usize)) {
    if let Some(last) = ranges.last_mut()
        && range.0 <= last.1 + 1
    {
        last.1 = last.1.max(range.1);
        return;
    }
    ranges.push(range);
}

type EmphasisMaps = (
    HashMap<usize, Vec<(usize, usize)>>,
    HashMap<usize, Vec<(usize, usize)>>,
);

/// Pair the k-th deleted line with the k-th added line of every hunk and
/// compute word-level emphasis ranges on the tab-normalized text.
fn build_line_emphasis(
    left_lines: &[String],
    right_lines: &[String],
    hunks: &[HunkSpan],
) -> EmphasisMaps {
    let mut left_map = HashMap::new();
    let mut right_map = HashMap::new();

    for hunk in hunks {
        let pairs = hunk.old_count.min(hunk.new_count);
        for k in 0..pairs {
            let old_index = hunk.old_anchor() + k;
            let new_index = hunk.new_anchor() + k;
            let (Some(old_line), Some(new_line)) =
                (left_lines.get(old_index), right_lines.get(new_index))
            else {
                continue;
            };
            if let Some((old_ranges, new_ranges)) = compute_line_emphasis(
                &crate::text::normalize_content(old_line),
                &crate::text::normalize_content(new_line),
            ) {
                if !old_ranges.is_empty() {
                    left_map.insert(old_index, old_ranges);
                }
                if !new_ranges.is_empty() {
                    right_map.insert(new_index, new_ranges);
                }
            }
        }
    }

    (left_map, right_map)
}

/// Like build_unified_rows, but hunk deletions and additions are zipped onto
/// shared rows (kind Changed) so side-by-side panes stay aligned; leftover
/// lines on the longer side get their own Deleted/Added rows.
pub(crate) fn build_aligned_rows(
    left_line_count: usize,
    right_line_count: usize,
    hunks: &[HunkSpan],
) -> Vec<UnifiedRow> {
    let mut rows = Vec::new();
    let mut left_index = 0usize;
    let mut right_index = 0usize;

    for hunk in hunks {
        let old_anchor = hunk.old_anchor();

        while left_index < old_anchor
            && left_index < left_line_count
            && right_index < right_line_count
        {
            rows.push(UnifiedRow {
                kind: UnifiedRowKind::Context,
                left_index: Some(left_index),
                right_index: Some(right_index),
            });
            left_index += 1;
            right_index += 1;
        }

        let mut old_remaining = hunk
            .old_count
            .min(left_line_count - left_index.min(left_line_count));
        let mut new_remaining = hunk
            .new_count
            .min(right_line_count - right_index.min(right_line_count));
        while old_remaining > 0 && new_remaining > 0 {
            rows.push(UnifiedRow {
                kind: UnifiedRowKind::Changed,
                left_index: Some(left_index),
                right_index: Some(right_index),
            });
            left_index += 1;
            right_index += 1;
            old_remaining -= 1;
            new_remaining -= 1;
        }
        while old_remaining > 0 {
            rows.push(UnifiedRow {
                kind: UnifiedRowKind::Deleted,
                left_index: Some(left_index),
                right_index: None,
            });
            left_index += 1;
            old_remaining -= 1;
        }
        while new_remaining > 0 {
            rows.push(UnifiedRow {
                kind: UnifiedRowKind::Added,
                left_index: None,
                right_index: Some(right_index),
            });
            right_index += 1;
            new_remaining -= 1;
        }
    }

    while left_index < left_line_count && right_index < right_line_count {
        rows.push(UnifiedRow {
            kind: UnifiedRowKind::Context,
            left_index: Some(left_index),
            right_index: Some(right_index),
        });
        left_index += 1;
        right_index += 1;
    }
    while left_index < left_line_count {
        rows.push(UnifiedRow {
            kind: UnifiedRowKind::Deleted,
            left_index: Some(left_index),
            right_index: None,
        });
        left_index += 1;
    }
    while right_index < right_line_count {
        rows.push(UnifiedRow {
            kind: UnifiedRowKind::Added,
            left_index: None,
            right_index: Some(right_index),
        });
        right_index += 1;
    }

    rows
}

fn aligned_rows_for_descriptor(
    descriptor: &DiffFileDescriptor,
    left_lines: &[String],
    right_lines: &[String],
    highlights: &FileLineHighlights,
) -> Vec<UnifiedRow> {
    if descriptor.base_source == FileContentSource::Missing {
        return (0..right_lines.len())
            .map(|index| UnifiedRow {
                kind: UnifiedRowKind::Added,
                left_index: None,
                right_index: Some(index),
            })
            .collect();
    }
    if descriptor.head_source == FileContentSource::Missing {
        return (0..left_lines.len())
            .map(|index| UnifiedRow {
                kind: UnifiedRowKind::Deleted,
                left_index: Some(index),
                right_index: None,
            })
            .collect();
    }

    build_aligned_rows(left_lines.len(), right_lines.len(), &highlights.hunks)
}

fn unified_rows_for_descriptor(
    descriptor: &DiffFileDescriptor,
    left_lines: &[String],
    right_lines: &[String],
    highlights: &FileLineHighlights,
) -> Vec<UnifiedRow> {
    // Added/deleted files have placeholder content on the missing side; show
    // only the real side instead of pairing against the placeholder line.
    if descriptor.base_source == FileContentSource::Missing {
        return (0..right_lines.len())
            .map(|index| UnifiedRow {
                kind: UnifiedRowKind::Added,
                left_index: None,
                right_index: Some(index),
            })
            .collect();
    }
    if descriptor.head_source == FileContentSource::Missing {
        return (0..left_lines.len())
            .map(|index| UnifiedRow {
                kind: UnifiedRowKind::Deleted,
                left_index: Some(index),
                right_index: None,
            })
            .collect();
    }

    build_unified_rows(left_lines.len(), right_lines.len(), &highlights.hunks)
}

pub(crate) fn build_file_views(
    repo_root: &Path,
    comparison: &ResolvedComparison,
    descriptors: &[DiffFileDescriptor],
) -> Vec<DiffFileView> {
    use rayon::prelude::*;

    // All git access happens up front in exactly two subprocesses: one
    // repo-wide `git diff --unified=0` for every file's hunk spans and one
    // `git cat-file --batch` for every commit-sourced blob, instead of the
    // previous 2-3 spawns per file. The par_iter below is pure CPU work
    // (rows, emphasis, review keys, syntax detection) over the prefetched
    // data. Order is preserved.
    let highlights_by_path = batch_line_highlights(repo_root, comparison, descriptors);
    let blob_specs = collect_blob_specs(comparison, descriptors);
    let blob_contents = batch_read_blobs(repo_root, &blob_specs);

    descriptors
        .par_iter()
        .map(|descriptor| {
            build_single_file_view(
                repo_root,
                comparison,
                descriptor,
                &blob_contents,
                &highlights_by_path,
            )
        })
        .collect()
}

fn build_single_file_view(
    repo_root: &Path,
    comparison: &ResolvedComparison,
    descriptor: &DiffFileDescriptor,
    blob_contents: &HashMap<String, BlobContent>,
    highlights_by_path: &HashMap<String, FileLineHighlights>,
) -> DiffFileView {
    let left_lines = match descriptor.base_source {
        FileContentSource::Missing => vec![MISSING_LEFT.to_string()],
        FileContentSource::WorkingTree => descriptor
            .base_path
            .as_deref()
            .map(|path| read_lines_at_working_tree(repo_root, path))
            .unwrap_or_else(|| vec![MISSING_LEFT.to_string()]),
        FileContentSource::Commit => descriptor
            .base_path
            .as_deref()
            .map(|path| {
                let spec = format!("{}:{}", comparison.base_commit, path);
                lines_for_commit_blob(blob_contents, &spec)
            })
            .unwrap_or_else(|| vec![MISSING_LEFT.to_string()]),
    };

    let right_lines = match descriptor.head_source {
        FileContentSource::Missing => vec![MISSING_RIGHT.to_string()],
        FileContentSource::WorkingTree => descriptor
            .head_path
            .as_deref()
            .map(|path| read_lines_at_working_tree(repo_root, path))
            .unwrap_or_else(|| vec![MISSING_RIGHT.to_string()]),
        FileContentSource::Commit => descriptor
            .head_path
            .as_deref()
            .map(|path| {
                let spec = format!("{}:{}", comparison.head_commit, path);
                lines_for_commit_blob(blob_contents, &spec)
            })
            .unwrap_or_else(|| vec![MISSING_RIGHT.to_string()]),
    };

    let line_highlights = highlights_for_descriptor(
        descriptor,
        highlights_by_path,
        left_lines.len(),
        right_lines.len(),
    );

    let unified_rows =
        unified_rows_for_descriptor(descriptor, &left_lines, &right_lines, &line_highlights);
    let aligned_rows =
        aligned_rows_for_descriptor(descriptor, &left_lines, &right_lines, &line_highlights);
    let (left_line_emphasis, right_line_emphasis) =
        build_line_emphasis(&left_lines, &right_lines, &line_highlights.hunks);

    DiffFileView {
        descriptor: descriptor.clone(),
        review_key: compute_review_key(descriptor, &left_lines, &right_lines),
        unified_rows,
        aligned_rows,
        left_line_emphasis,
        right_line_emphasis,
        left_language: detect_syntax_name(descriptor.base_path.as_deref(), &left_lines),
        right_language: detect_syntax_name(descriptor.head_path.as_deref(), &right_lines),
        left_deleted_line_indexes: line_highlights.left_deleted_line_indexes,
        right_added_line_indexes: line_highlights.right_added_line_indexes,
        left_max_content_length: get_max_normalized_line_width(&left_lines),
        right_max_content_length: get_max_normalized_line_width(&right_lines),
        left_lines,
        right_lines,
    }
}

#[cfg(test)]
mod tests {
    use crate::model::FileContentSource;

    use crate::model::{HunkSpan, UnifiedRowKind};

    use super::{
        BlobContent, build_unified_rows, detect_syntax_name, is_binary_content,
        parse_cat_file_batch_output, parse_diff_name_status_output,
        parse_line_highlights_from_patch, split_into_lines, unquote_c_style_path,
    };

    fn kinds(rows: &[crate::model::UnifiedRow]) -> Vec<UnifiedRowKind> {
        rows.iter().map(|row| row.kind).collect()
    }

    #[test]
    fn line_emphasis_marks_changed_middle() {
        let result = super::compute_line_emphasis("let total = a;", "let count = a;");
        let (old_ranges, new_ranges) = result.expect("ranges");

        // The differing chars of total/count, not the shared 't'/'o' edges.
        assert!(!old_ranges.is_empty());
        assert!(!new_ranges.is_empty());
        assert!(
            old_ranges
                .iter()
                .all(|(start, end)| *start >= 4 && *end <= 9)
        );
        assert!(
            new_ranges
                .iter()
                .all(|(start, end)| *start >= 4 && *end <= 9)
        );
    }

    #[test]
    fn line_emphasis_separated_edits_yield_separate_ranges() {
        // Two distinct edits: 'aaa'->'bbb' at the start and 'xxx'->'yyy' at
        // the end. The middle must NOT be emphasized.
        let result = super::compute_line_emphasis("aaa middle stays xxx", "bbb middle stays yyy");
        let (old_ranges, new_ranges) = result.expect("ranges");

        assert_eq!(old_ranges.len(), 2);
        assert_eq!(new_ranges.len(), 2);
        assert_eq!(old_ranges[0], (0, 3));
        assert_eq!(old_ranges[1], (17, 20));
        // The unchanged middle (chars 3..17) is in no range.
        assert!(old_ranges.iter().all(|(s, e)| *e <= 3 || *s >= 17));
    }

    #[test]
    fn line_emphasis_handles_pure_insertion() {
        let result = super::compute_line_emphasis("foo(a)", "foo(a, b)");
        let (old_ranges, new_ranges) = result.expect("ranges");

        assert!(old_ranges.is_empty() || old_ranges.iter().all(|(s, e)| s == e));
        assert!(!new_ranges.is_empty());
    }

    #[test]
    fn line_emphasis_skips_identical_and_disjoint_lines() {
        assert!(super::compute_line_emphasis("same", "same").is_none());
        assert!(super::compute_line_emphasis("abc", "xyz").is_none());
    }

    #[test]
    fn line_emphasis_isolates_middle_token_amid_repeated_punctuation() {
        // A code line dense with repeated punctuation (parens, commas, spaces)
        // where only the middle argument changes. Histogram anchors on the
        // surrounding low-frequency context so emphasis stays tight on `bar`
        // -> `baz` and does not bleed into the identical `foo(...)`/`, qux)`
        // edges.
        let old = "    foo(bar, qux);";
        let new = "    foo(baz, qux);";
        let (old_ranges, new_ranges) = super::compute_line_emphasis(old, new).expect("ranges");

        // `bar`/`baz` differ only in the final char (index 10). Emphasis must
        // sit inside the argument, not span the shared `foo(`/`, qux);`.
        assert!(!old_ranges.is_empty());
        assert!(!new_ranges.is_empty());
        assert!(
            old_ranges.iter().all(|(s, e)| *s >= 8 && *e <= 11),
            "old emphasis bled outside the changed token: {old_ranges:?}"
        );
        assert!(
            new_ranges.iter().all(|(s, e)| *s >= 8 && *e <= 11),
            "new emphasis bled outside the changed token: {new_ranges:?}"
        );
        // The shared leading `    foo(` (chars 0..8) is never emphasized.
        assert!(old_ranges.iter().all(|(s, _)| *s >= 8));
        assert!(new_ranges.iter().all(|(s, _)| *s >= 8));
    }

    #[test]
    fn line_emphasis_repeated_tokens_emphasize_only_removed_span() {
        // Deleting one repeated argument from a list of identical-looking
        // tokens. The emphasis must mark a single contiguous removed span,
        // not scatter across every repeat. (Regression guard for the
        // algorithm swap — Myers and Histogram agree here, and must keep
        // agreeing.)
        let old = "call(x, x, x, x)";
        let new = "call(x, x, x)";
        let (old_ranges, new_ranges) = super::compute_line_emphasis(old, new).expect("ranges");

        assert_eq!(
            old_ranges.len(),
            1,
            "expected one removed span: {old_ranges:?}"
        );
        assert!(
            new_ranges.is_empty(),
            "deletion should not add new emphasis: {new_ranges:?}"
        );
        // Removed span length is the `, x` (3 chars) that disappeared.
        let (s, e) = old_ranges[0];
        assert_eq!(e - s, 3);
    }

    #[test]
    fn unified_rows_for_modification_hunk() {
        // old: a X c / new: a Y c — line 2 changed.
        let hunks = [HunkSpan {
            old_start: 2,
            old_count: 1,
            new_start: 2,
            new_count: 1,
        }];

        let rows = build_unified_rows(3, 3, &hunks);

        assert_eq!(
            kinds(&rows),
            vec![
                UnifiedRowKind::Context,
                UnifiedRowKind::Deleted,
                UnifiedRowKind::Added,
                UnifiedRowKind::Context,
            ]
        );
        assert_eq!(rows[0].left_index, Some(0));
        assert_eq!(rows[0].right_index, Some(0));
        assert_eq!(rows[1].left_index, Some(1));
        assert_eq!(rows[1].right_index, None);
        assert_eq!(rows[2].right_index, Some(1));
        assert_eq!(rows[3].left_index, Some(2));
        assert_eq!(rows[3].right_index, Some(2));
    }

    #[test]
    fn unified_rows_for_pure_insertion() {
        // git reports insertions as @@ -N,0 +M,k @@ where N is the line
        // BEFORE the insertion point.
        let hunks = [HunkSpan {
            old_start: 1,
            old_count: 0,
            new_start: 2,
            new_count: 2,
        }];

        let rows = build_unified_rows(2, 4, &hunks);

        assert_eq!(
            kinds(&rows),
            vec![
                UnifiedRowKind::Context,
                UnifiedRowKind::Added,
                UnifiedRowKind::Added,
                UnifiedRowKind::Context,
            ]
        );
        assert_eq!(rows[1].right_index, Some(1));
        assert_eq!(rows[3].left_index, Some(1));
        assert_eq!(rows[3].right_index, Some(3));
    }

    #[test]
    fn unified_rows_for_pure_deletion() {
        let hunks = [HunkSpan {
            old_start: 2,
            old_count: 2,
            new_start: 1,
            new_count: 0,
        }];

        let rows = build_unified_rows(4, 2, &hunks);

        assert_eq!(
            kinds(&rows),
            vec![
                UnifiedRowKind::Context,
                UnifiedRowKind::Deleted,
                UnifiedRowKind::Deleted,
                UnifiedRowKind::Context,
            ]
        );
        assert_eq!(rows[3].left_index, Some(3));
        assert_eq!(rows[3].right_index, Some(1));
    }

    #[test]
    fn unified_rows_for_multiple_hunks() {
        let hunks = [
            HunkSpan {
                old_start: 1,
                old_count: 1,
                new_start: 1,
                new_count: 1,
            },
            HunkSpan {
                old_start: 3,
                old_count: 0,
                new_start: 4,
                new_count: 1,
            },
        ];

        let rows = build_unified_rows(3, 4, &hunks);

        assert_eq!(
            kinds(&rows),
            vec![
                UnifiedRowKind::Deleted,
                UnifiedRowKind::Added,
                UnifiedRowKind::Context,
                UnifiedRowKind::Context,
                UnifiedRowKind::Added,
            ]
        );
    }

    #[test]
    fn aligned_rows_pair_modifications_on_shared_rows() {
        // old: a X c / new: a Y c — X and Y share a Changed row.
        let hunks = [HunkSpan {
            old_start: 2,
            old_count: 1,
            new_start: 2,
            new_count: 1,
        }];

        let rows = super::build_aligned_rows(3, 3, &hunks);

        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].kind, UnifiedRowKind::Changed);
        assert_eq!(rows[1].left_index, Some(1));
        assert_eq!(rows[1].right_index, Some(1));
    }

    #[test]
    fn aligned_rows_pad_the_shorter_side_of_a_hunk() {
        // 1 deletion replaced by 3 additions: 1 Changed row + 2 Added rows
        // with a blank left pane — the panes stay aligned afterwards.
        let hunks = [HunkSpan {
            old_start: 2,
            old_count: 1,
            new_start: 2,
            new_count: 3,
        }];

        let rows = super::build_aligned_rows(3, 5, &hunks);

        assert_eq!(rows.len(), 5);
        assert_eq!(rows[1].kind, UnifiedRowKind::Changed);
        assert_eq!(rows[2].kind, UnifiedRowKind::Added);
        assert_eq!(rows[2].left_index, None);
        assert_eq!(rows[3].kind, UnifiedRowKind::Added);
        // Context after the hunk pairs left line 2 with right line 4.
        assert_eq!(rows[4].kind, UnifiedRowKind::Context);
        assert_eq!(rows[4].left_index, Some(2));
        assert_eq!(rows[4].right_index, Some(4));
    }

    #[test]
    fn aligned_rows_pure_insertion_blanks_left_pane() {
        let hunks = [HunkSpan {
            old_start: 1,
            old_count: 0,
            new_start: 2,
            new_count: 2,
        }];

        let rows = super::build_aligned_rows(2, 4, &hunks);

        assert_eq!(rows.len(), 4);
        assert_eq!(rows[1].kind, UnifiedRowKind::Added);
        assert_eq!(rows[1].left_index, None);
        assert_eq!(rows[3].left_index, Some(1));
        assert_eq!(rows[3].right_index, Some(3));
    }

    #[test]
    fn unified_rows_without_hunks_are_all_context() {
        let rows = build_unified_rows(3, 3, &[]);

        assert_eq!(kinds(&rows), vec![UnifiedRowKind::Context; 3]);
    }

    #[test]
    fn unified_rows_degrade_gracefully_on_length_mismatch() {
        // No hunks but files differ in length: leftovers become plain
        // additions instead of panicking.
        let rows = build_unified_rows(2, 4, &[]);

        assert_eq!(
            kinds(&rows),
            vec![
                UnifiedRowKind::Context,
                UnifiedRowKind::Context,
                UnifiedRowKind::Added,
                UnifiedRowKind::Added,
            ]
        );
    }

    #[test]
    fn parse_name_status_rename_entry() {
        let raw = b"R100\0old.txt\0new.txt\0";
        let descriptors = parse_diff_name_status_output(
            raw,
            FileContentSource::Commit,
            FileContentSource::Commit,
        );

        assert_eq!(descriptors.len(), 1);
        assert_eq!(descriptors[0].display_path, "old.txt -> new.txt");
    }

    #[test]
    fn split_batch_diff_output_splits_per_file_sections() {
        let diff_output = concat!(
            "diff --git a/src/a.rs b/src/a.rs\n",
            "index 1111111..2222222 100644\n",
            "--- a/src/a.rs\n",
            "+++ b/src/a.rs\n",
            "@@ -2,1 +2,2 @@\n",
            "-old\n",
            "+new\n",
            "+more\n",
            "diff --git a/old name.txt b/new name.txt\n",
            "similarity index 90%\n",
            "rename from old name.txt\n",
            "rename to new name.txt\n",
            "index 3333333..4444444 100644\n",
            // Git appends a trailing tab after paths containing spaces.
            "--- a/old name.txt\t\n",
            "+++ b/new name.txt\t\n",
            "@@ -1,1 +1,1 @@\n",
            "-x\n",
            "+y\n",
            "diff --git a/gone.txt b/gone.txt\n",
            "deleted file mode 100644\n",
            "index 5555555..0000000\n",
            "--- a/gone.txt\n",
            "+++ /dev/null\n",
            "@@ -1,2 +0,0 @@\n",
            "-a\n",
            "-b\n",
        );

        let highlights_by_path = super::split_batch_diff_output(diff_output);

        assert_eq!(highlights_by_path.len(), 3);

        let modified = highlights_by_path.get("src/a.rs").expect("modified file");
        assert_eq!(
            modified.hunks,
            vec![HunkSpan {
                old_start: 2,
                old_count: 1,
                new_start: 2,
                new_count: 2,
            }]
        );

        // Rename with a path containing spaces is keyed by the head path.
        let renamed = highlights_by_path
            .get("new name.txt")
            .expect("renamed file");
        assert!(renamed.left_deleted_line_indexes.contains(&0));
        assert!(renamed.right_added_line_indexes.contains(&0));

        // Deletion to /dev/null falls back to the base path.
        let deleted = highlights_by_path.get("gone.txt").expect("deleted file");
        assert!(deleted.left_deleted_line_indexes.contains(&0));
        assert!(deleted.left_deleted_line_indexes.contains(&1));
        assert!(deleted.right_added_line_indexes.is_empty());
    }

    #[test]
    fn split_batch_diff_output_keys_pure_renames_by_rename_to() {
        // 100% renames have no ---/+++ lines and no hunks.
        let diff_output = concat!(
            "diff --git a/moved.txt b/renamed-only.txt\n",
            "similarity index 100%\n",
            "rename from moved.txt\n",
            "rename to renamed-only.txt\n",
        );

        let highlights_by_path = super::split_batch_diff_output(diff_output);

        let renamed = highlights_by_path
            .get("renamed-only.txt")
            .expect("pure rename");
        assert!(renamed.hunks.is_empty());
        assert!(renamed.left_deleted_line_indexes.is_empty());
        assert!(renamed.right_added_line_indexes.is_empty());
    }

    #[test]
    fn split_batch_diff_output_unquotes_c_style_paths() {
        let diff_output = concat!(
            "diff --git \"a/sp\\303\\244cial.txt\" \"b/sp\\303\\244cial.txt\"\n",
            "index 1111111..2222222 100644\n",
            "--- \"a/sp\\303\\244cial.txt\"\n",
            "+++ \"b/sp\\303\\244cial.txt\"\n",
            "@@ -1,1 +1,1 @@\n",
            "-x\n",
            "+y\n",
        );

        let highlights_by_path = super::split_batch_diff_output(diff_output);

        assert!(highlights_by_path.contains_key("sp\u{e4}cial.txt"));
    }

    #[test]
    fn parse_cat_file_batch_output_handles_found_and_missing() {
        let raw_output =
            b"1111111 blob 5\nhello\ndeadbeef:nope.txt missing\n2222222 blob 0\n\n".as_slice();

        let responses = super::parse_cat_file_batch_output(raw_output, 3);

        assert_eq!(
            responses,
            vec![
                super::BlobContent::Found(b"hello".to_vec()),
                super::BlobContent::Missing,
                super::BlobContent::Found(Vec::new()),
            ]
        );
    }

    #[test]
    fn parse_cat_file_batch_output_pads_truncated_output_with_missing() {
        let raw_output = b"1111111 blob 5\nhel".as_slice();

        let responses = super::parse_cat_file_batch_output(raw_output, 2);

        assert_eq!(
            responses,
            vec![super::BlobContent::Missing, super::BlobContent::Missing]
        );
    }

    #[test]
    fn parse_line_highlights_tracks_deleted_and_added_ranges() {
        let patch = "@@ -2,2 +5,3 @@";
        let highlights = parse_line_highlights_from_patch(patch);

        assert!(highlights.left_deleted_line_indexes.contains(&1));
        assert!(highlights.left_deleted_line_indexes.contains(&2));
        assert!(highlights.right_added_line_indexes.contains(&4));
        assert!(highlights.right_added_line_indexes.contains(&6));
    }

    #[test]
    fn split_into_lines_trims_trailing_newline() {
        let lines = split_into_lines("a\nb\n");
        assert_eq!(lines, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn detect_syntax_uses_filename_token_when_no_extension() {
        let lines = vec!["echo hello".to_string()];
        let detected = detect_syntax_name(Some("bash"), &lines);
        assert_eq!(detected.as_deref(), Some("Bourne Again Shell (bash)"));
    }

    #[test]
    fn detect_syntax_uses_extension_when_available() {
        let lines = vec!["fn main() {}".to_string()];
        let detected = detect_syntax_name(Some("src/main.rs"), &lines);
        assert_eq!(detected.as_deref(), Some("Rust"));
    }

    #[test]
    fn detect_syntax_uses_shebang_for_extensionless_files() {
        let lines = vec!["#!/usr/bin/env bash".to_string(), "echo hello".to_string()];
        let detected = detect_syntax_name(Some("scripts/release"), &lines);
        assert_eq!(detected.as_deref(), Some("Bourne Again Shell (bash)"));
    }

    #[test]
    fn detect_syntax_uses_bundled_tsx_grammar() {
        let lines = vec!["export const App = () => <main>Hello</main>;".to_string()];
        let detected = detect_syntax_name(Some("src/App.tsx"), &lines);
        assert_eq!(detected.as_deref(), Some("TSX (scry)"));
    }

    #[test]
    fn detect_syntax_uses_bundled_jsx_grammar() {
        let lines = vec!["export default () => <main>Hello</main>;".to_string()];
        let detected = detect_syntax_name(Some("src/App.jsx"), &lines);
        assert_eq!(detected.as_deref(), Some("JSX (scry)"));
    }

    #[test]
    fn detect_syntax_uses_bundled_typescript_grammar() {
        let lines = vec!["const answer: number = 42;".to_string()];
        let detected = detect_syntax_name(Some("src/types.ts"), &lines);
        assert_eq!(detected.as_deref(), Some("TypeScript (scry)"));
    }

    #[test]
    fn detect_syntax_uses_bundled_handlebars_grammar() {
        let lines = vec!["<h1>{{title}}</h1>".to_string()];
        let detected = detect_syntax_name(Some("templates/view.hbs"), &lines);
        assert_eq!(detected.as_deref(), Some("Handlebars (scry)"));
    }

    #[test]
    fn detect_syntax_uses_bundled_dotenv_grammar_for_dotenv_file() {
        let lines = vec!["API_KEY=secret".to_string()];
        let detected = detect_syntax_name(Some(".env"), &lines);
        assert_eq!(detected.as_deref(), Some("Dotenv (scry)"));
    }

    #[test]
    fn detect_syntax_uses_bundled_dotenv_grammar_for_dotenv_variant_file() {
        let lines = vec!["NEXT_PUBLIC_URL=https://example.com".to_string()];
        let detected = detect_syntax_name(Some("config/.env.example"), &lines);
        assert_eq!(detected.as_deref(), Some("Dotenv (scry)"));
    }

    #[test]
    fn detect_syntax_uses_bundled_dotenv_grammar_for_any_dotenv_suffix() {
        let lines = vec!["NEXT_PUBLIC_URL=https://example.com".to_string()];
        let detected = detect_syntax_name(Some("config/.env.production.local"), &lines);
        assert_eq!(detected.as_deref(), Some("Dotenv (scry)"));
    }

    #[test]
    fn detect_syntax_uses_bundled_kotlin_grammar() {
        let lines = vec!["fun main() = println(\"Hello\")".to_string()];
        let detected = detect_syntax_name(Some("src/main.kt"), &lines);
        assert_eq!(detected.as_deref(), Some("Kotlin (scry)"));
    }

    #[test]
    fn detect_syntax_returns_none_for_unknown_content() {
        let lines = vec!["this should not match a known first-line rule".to_string()];
        let detected = detect_syntax_name(Some("notes.customext"), &lines);
        assert_eq!(detected, None);
    }

    #[test]
    fn unquote_c_style_path_decodes_octal_escapes_to_utf8() {
        // \303\244 is the UTF-8 byte pair for 'ä'.
        assert_eq!(unquote_c_style_path(r#""a/sp\303\244cial""#), "a/späcial");
    }

    #[test]
    fn unquote_c_style_path_handles_named_and_literal_escapes() {
        assert_eq!(unquote_c_style_path(r#""a\tb\nc""#), "a\tb\nc");
        assert_eq!(unquote_c_style_path(r#""a\\b\"c""#), "a\\b\"c");
    }

    #[test]
    fn unquote_c_style_path_passes_unquoted_input_through() {
        assert_eq!(unquote_c_style_path("plain/path.rs"), "plain/path.rs");
    }

    #[test]
    fn unquote_c_style_path_tolerates_trailing_backslash() {
        // A backslash with no following byte must not panic; it is dropped.
        assert_eq!(unquote_c_style_path(r#""x\""#), "x");
    }

    #[test]
    fn is_binary_content_detects_nul_only_within_the_sample_window() {
        assert!(!is_binary_content(b""));
        assert!(!is_binary_content(b"plain text"));
        assert!(is_binary_content(b"abc\0def"));
        // A NUL beyond the 8192-byte sample window is not detected.
        let mut big = vec![b'a'; 8192];
        big.push(0);
        assert!(!is_binary_content(&big));
        // ...but a NUL at the last sampled byte is.
        let mut edge = vec![b'a'; 8191];
        edge.push(0);
        assert!(is_binary_content(&edge));
    }

    #[test]
    fn split_into_lines_handles_empty_crlf_and_trailing_newline() {
        assert_eq!(split_into_lines(""), vec![String::new()]);
        assert_eq!(split_into_lines("\n"), vec![String::new()]);
        assert_eq!(split_into_lines("a\nb"), vec!["a", "b"]);
        // A trailing newline does not add a spurious empty final line.
        assert_eq!(split_into_lines("a\nb\n"), vec!["a", "b"]);
        // CRLF normalizes to LF before splitting.
        assert_eq!(split_into_lines("a\r\nb\r\n"), vec!["a", "b"]);
    }

    #[test]
    fn parse_cat_file_batch_output_reads_found_missing_and_empty() {
        let out = b"sha1 blob 5\nhello\nmissingspec missing\nsha2 blob 0\n\n";
        let parsed = parse_cat_file_batch_output(out, 3);
        assert_eq!(
            parsed,
            vec![
                BlobContent::Found(b"hello".to_vec()),
                BlobContent::Missing,
                BlobContent::Found(Vec::new()),
            ]
        );
    }

    #[test]
    fn parse_cat_file_batch_output_body_may_contain_newlines() {
        // size=5 spans the inner newline; the cursor must advance by size, not
        // resync on the embedded '\n'.
        let out = b"sha blob 5\nhe\nlo\n";
        assert_eq!(
            parse_cat_file_batch_output(out, 1),
            vec![BlobContent::Found(b"he\nlo".to_vec())]
        );
    }

    #[test]
    fn parse_cat_file_batch_output_pads_short_output_with_missing() {
        let parsed = parse_cat_file_batch_output(b"sha blob 1\nx\n", 3);
        assert_eq!(
            parsed,
            vec![
                BlobContent::Found(b"x".to_vec()),
                BlobContent::Missing,
                BlobContent::Missing,
            ]
        );
    }

    /// Real-git integration: build views from an actual modification commit,
    /// exercising the `git cat-file --batch` blob reads and the hunk-highlight
    /// batching against a live repo (not canned strings).
    mod integration {
        use std::path::Path;
        use std::process::Command;

        use tempfile::TempDir;

        use crate::diff::{build_file_views, get_diff_file_descriptors};
        use crate::git::get_repository_root;
        use crate::model::{ResolvedComparison, StrategyId};

        fn git_available() -> bool {
            Command::new("git")
                .arg("--version")
                .output()
                .map(|out| out.status.success())
                .unwrap_or(false)
        }

        /// Resolve a revspec to a full commit SHA via raw `git rev-parse`.
        fn rev_parse(repo_root: &Path, revspec: &str) -> String {
            let out = Command::new("git")
                .args(["rev-parse", revspec])
                .current_dir(repo_root)
                .output()
                .expect("rev-parse spawns");
            assert!(out.status.success(), "rev-parse {revspec} failed");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        }

        /// Build a range `ResolvedComparison` directly (the resolver itself is
        /// private to `git.rs`; here we only need its output shape).
        fn range_comparison(base_commit: String, head_commit: String) -> ResolvedComparison {
            ResolvedComparison {
                strategy_id: StrategyId::Range,
                base_ref: "HEAD~1".to_string(),
                head_ref: "HEAD".to_string(),
                base_commit,
                head_commit,
                summary: "HEAD~1..HEAD".to_string(),
                details: Vec::new(),
                ahead_count: None,
                includes_uncommitted: false,
                pathspec: Vec::new(),
            }
        }

        fn git(cwd: &Path, args: &[&str]) {
            let out = Command::new("git")
                .args([
                    "-c",
                    "user.email=test@scry.invalid",
                    "-c",
                    "user.name=Scry Test",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "init.defaultBranch=main",
                ])
                .args(args)
                .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00 +0000")
                .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00 +0000")
                .current_dir(cwd)
                .output()
                .expect("git spawns");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        fn build_file_views_reads_blobs_and_highlights_for_a_modification() {
            if !git_available() {
                return;
            }
            let repo = TempDir::new().expect("tempdir");
            let root = repo.path();
            git(root, &["init", "-q"]);

            std::fs::write(root.join("code.txt"), "alpha\nbeta\ngamma\n").unwrap();
            git(root, &["add", "."]);
            git(root, &["commit", "-qm", "initial"]);

            // Change the middle line only.
            std::fs::write(root.join("code.txt"), "alpha\nBETA\ngamma\n").unwrap();
            git(root, &["commit", "-aqm", "modify"]);

            let repo_root = get_repository_root(root).expect("repo root");
            let comparison = range_comparison(
                rev_parse(&repo_root, "HEAD~1"),
                rev_parse(&repo_root, "HEAD"),
            );
            let descriptors =
                get_diff_file_descriptors(&repo_root, &comparison).expect("descriptors");
            assert_eq!(descriptors.len(), 1);
            assert_eq!(descriptors[0].raw_status, "M");

            let views = build_file_views(&repo_root, &comparison, &descriptors);
            assert_eq!(views.len(), 1);
            let view = &views[0];
            // Base blob and head blob both read back through cat-file.
            assert_eq!(view.left_lines, vec!["alpha", "beta", "gamma"]);
            assert_eq!(view.right_lines, vec!["alpha", "BETA", "gamma"]);
            // The changed middle line (index 1) is marked on both panes.
            assert!(view.left_deleted_line_indexes.contains(&1));
            assert!(view.right_added_line_indexes.contains(&1));
            // Unchanged lines are not marked.
            assert!(!view.right_added_line_indexes.contains(&0));
        }
    }
}

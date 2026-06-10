//! Git subprocess execution and comparison-strategy resolution.
//!
//! Wraps `git` invocations (`run_git`/`run_git_text`) and resolves a
//! [`crate::model::ResolvedComparison`] from CLI options via one of the
//! strategies: `upstream-ahead` (default), explicit `range`, or
//! `only-uncommitted`. Also lists the commits in a range and builds
//! single-commit scopes (`parent..commit`, root commits against the empty tree)
//! for the commit-browsing overlay.

use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail};

use crate::{
    cli::CliOptions,
    model::{ResolvedComparison, StrategyId},
};

pub(crate) fn run_git<I, S>(args: I, cwd: &Path) -> Result<Vec<u8>>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args_vec: Vec<OsString> = args
        .into_iter()
        .map(|arg| arg.as_ref().to_os_string())
        .collect();

    let output = Command::new("git")
        .args(&args_vec)
        .current_dir(cwd)
        .output()
        .with_context(|| format!("failed to run git in {}", cwd.display()))?;

    let stderr_text = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !output.status.success() {
        let command = format!(
            "git {}",
            args_vec
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        );

        let details = if stderr_text.is_empty() {
            format!("exit status {}", output.status)
        } else {
            stderr_text
        };

        bail!("{command} failed: {details}");
    }

    Ok(output.stdout)
}

pub(crate) fn run_git_text<I, S>(args: I, cwd: &Path) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = run_git(args, cwd)?;
    Ok(String::from_utf8_lossy(&output).into_owned())
}

fn parse_usize_value(raw: &str, context: &str) -> Result<usize> {
    raw.trim()
        .parse::<usize>()
        .with_context(|| format!("unable to parse {context}: {}", raw.trim()))
}

pub(crate) fn get_repository_root(cwd: &Path) -> Result<PathBuf> {
    let output = run_git_text(["rev-parse", "--show-toplevel"], cwd)?;
    Ok(PathBuf::from(output.trim()))
}

fn resolve_upstream_ahead_comparison(
    repo_root: &Path,
    head_ref: &str,
) -> Result<ResolvedComparison> {
    let upstream_ref = match run_git_text(
        [
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}",
        ],
        repo_root,
    ) {
        Ok(value) => value.trim().to_string(),
        Err(_) => {
            bail!(
                "No upstream branch configured for the current branch. Use --strategy range --base <git-ref> instead."
            )
        }
    };

    let current_branch = run_git_text(["rev-parse", "--abbrev-ref", "HEAD"], repo_root)?
        .trim()
        .to_string();
    let base_commit = run_git_text(
        ["rev-parse", &format!("{upstream_ref}^{{commit}}")],
        repo_root,
    )?
    .trim()
    .to_string();
    let head_commit = run_git_text(["rev-parse", &format!("{head_ref}^{{commit}}")], repo_root)?
        .trim()
        .to_string();
    let ahead_count_raw = run_git_text(
        [
            "rev-list",
            "--count",
            &format!("{upstream_ref}..{head_ref}"),
        ],
        repo_root,
    )?;
    let behind_count_raw = run_git_text(
        [
            "rev-list",
            "--count",
            &format!("{head_ref}..{upstream_ref}"),
        ],
        repo_root,
    )?;

    let ahead_count = parse_usize_value(&ahead_count_raw, "ahead count")?;
    let behind_count = parse_usize_value(&behind_count_raw, "behind count")?;

    Ok(ResolvedComparison {
        strategy_id: StrategyId::UpstreamAhead,
        base_ref: upstream_ref.clone(),
        head_ref: head_ref.to_string(),
        base_commit,
        head_commit,
        summary: format!("{upstream_ref}..{head_ref}"),
        details: vec![
            format!("branch: {current_branch}"),
            format!("upstream: {upstream_ref}"),
            format!("ahead: {ahead_count}"),
            format!("behind: {behind_count}"),
        ],
        ahead_count: Some(ahead_count),
        includes_uncommitted: false,
    })
}

fn resolve_range_comparison(
    repo_root: &Path,
    base_ref: &str,
    head_ref: &str,
) -> Result<ResolvedComparison> {
    let base_commit = run_git_text(["rev-parse", &format!("{base_ref}^{{commit}}")], repo_root)?
        .trim()
        .to_string();
    let head_commit = run_git_text(["rev-parse", &format!("{head_ref}^{{commit}}")], repo_root)?
        .trim()
        .to_string();
    let commit_count_raw = run_git_text(
        ["rev-list", "--count", &format!("{base_ref}..{head_ref}")],
        repo_root,
    )?;
    let commit_count = parse_usize_value(&commit_count_raw, "commit count")?;

    Ok(ResolvedComparison {
        strategy_id: StrategyId::Range,
        base_ref: base_ref.to_string(),
        head_ref: head_ref.to_string(),
        base_commit,
        head_commit,
        summary: format!("{base_ref}..{head_ref}"),
        details: vec![format!("commits in range: {commit_count}")],
        ahead_count: None,
        includes_uncommitted: false,
    })
}

fn resolve_only_uncommitted_comparison(repo_root: &Path) -> Result<ResolvedComparison> {
    let current_branch = run_git_text(["rev-parse", "--abbrev-ref", "HEAD"], repo_root)?
        .trim()
        .to_string();
    let head_commit = run_git_text(["rev-parse", "HEAD^{commit}"], repo_root)?
        .trim()
        .to_string();

    Ok(ResolvedComparison {
        strategy_id: StrategyId::OnlyUncommitted,
        base_ref: current_branch.clone(),
        head_ref: current_branch.clone(),
        base_commit: head_commit.clone(),
        head_commit,
        summary: format!("{current_branch}..WORKTREE"),
        details: vec![
            format!("branch: {current_branch}"),
            "mode: only-uncommitted".to_string(),
        ],
        ahead_count: None,
        includes_uncommitted: true,
    })
}

/// Git's well-known empty-tree object: the diff base for a root commit,
/// which has no parent to compare against.
pub(crate) const EMPTY_TREE_HASH: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// Maximum subject characters kept in a commit-scoped comparison summary.
const COMMIT_SUMMARY_SUBJECT_WIDTH: usize = 48;

/// One commit of a comparison range, as listed in the commit-browsing overlay.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CommitEntry {
    pub(crate) short_sha: String,
    pub(crate) subject: String,
    pub(crate) relative_time: String,
}

/// Parse `git log --format=%h%x09%s%x09%ar` output. The subject is the middle
/// field, so the sha splits off the front and the relative time off the back —
/// a tab inside the subject does not shift the time column.
fn parse_commit_log(raw: &str) -> Vec<CommitEntry> {
    raw.lines()
        .filter_map(|line| {
            let line = line.trim_end();
            let (short_sha, rest) = line.split_once('\t')?;
            let (subject, relative_time) = rest.rsplit_once('\t')?;
            if short_sha.is_empty() {
                return None;
            }
            Some(CommitEntry {
                short_sha: short_sha.to_string(),
                subject: subject.to_string(),
                relative_time: relative_time.to_string(),
            })
        })
        .collect()
}

/// Commits reachable from `head_commit` but not `base_commit`, newest first.
pub(crate) fn get_commits_in_range(
    repo_root: &Path,
    base_commit: &str,
    head_commit: &str,
) -> Result<Vec<CommitEntry>> {
    let output = run_git_text(
        [
            "log",
            "--format=%h%x09%s%x09%ar",
            &format!("{base_commit}..{head_commit}"),
        ],
        repo_root,
    )?;
    Ok(parse_commit_log(&output))
}

/// Most recent commits reachable from `head_commit`, newest first (up to
/// `limit`). Unlike `get_commits_in_range`, this isn't bounded by a base — it
/// surfaces history when the working tree is clean (e.g. `--only-uncommitted`
/// with nothing staged), so the empty state can offer commits to review.
pub(crate) fn get_recent_commits(
    repo_root: &Path,
    head_commit: &str,
    limit: usize,
) -> Result<Vec<CommitEntry>> {
    let output = run_git_text(
        [
            "log",
            "--format=%h%x09%s%x09%ar",
            &format!("--max-count={limit}"),
            head_commit,
        ],
        repo_root,
    )?;
    Ok(parse_commit_log(&output))
}

fn truncate_subject(subject: &str, width: usize) -> String {
    let chars: Vec<char> = subject.chars().collect();
    if chars.len() <= width {
        return subject.to_string();
    }
    let head: String = chars[..width.saturating_sub(1)].iter().collect();
    format!("{head}\u{2026}")
}

/// Comparison scoped to a single commit: parent..commit. A root commit has no
/// parent, so its base falls back to git's empty tree (the whole commit shows
/// as added).
fn build_commit_scope_comparison(
    entry: &CommitEntry,
    head_commit: &str,
    parent_commit: Option<&str>,
) -> ResolvedComparison {
    ResolvedComparison {
        strategy_id: StrategyId::Range,
        base_ref: format!("{}^", entry.short_sha),
        head_ref: entry.short_sha.clone(),
        base_commit: parent_commit.unwrap_or(EMPTY_TREE_HASH).to_string(),
        head_commit: head_commit.to_string(),
        summary: format!(
            "{} {}",
            entry.short_sha,
            truncate_subject(&entry.subject, COMMIT_SUMMARY_SUBJECT_WIDTH)
        ),
        details: vec![
            format!("commit: {} {}", entry.short_sha, entry.subject),
            format!("authored: {}", entry.relative_time),
        ],
        ahead_count: None,
        includes_uncommitted: false,
    }
}

/// Resolve a commit entry into a parent..commit comparison via git.
pub(crate) fn resolve_commit_comparison(
    repo_root: &Path,
    entry: &CommitEntry,
) -> Result<ResolvedComparison> {
    let head_commit = run_git_text(
        ["rev-parse", &format!("{}^{{commit}}", entry.short_sha)],
        repo_root,
    )?
    .trim()
    .to_string();
    // Root commits have no parent; rev-parse fails and we diff against the
    // empty tree instead.
    let parent_commit = run_git_text(
        ["rev-parse", &format!("{}^^{{commit}}", entry.short_sha)],
        repo_root,
    )
    .ok()
    .map(|value| value.trim().to_string());
    Ok(build_commit_scope_comparison(
        entry,
        &head_commit,
        parent_commit.as_deref(),
    ))
}

pub(crate) fn resolve_comparison(
    repo_root: &Path,
    options: &CliOptions,
) -> Result<ResolvedComparison> {
    if options.only_uncommitted {
        return resolve_only_uncommitted_comparison(repo_root);
    }

    match options.strategy_id {
        StrategyId::Range => {
            let base_ref = options
                .base_ref
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("missing base reference for range strategy"))?;
            resolve_range_comparison(repo_root, base_ref, &options.head_ref)
        }
        StrategyId::UpstreamAhead => {
            resolve_upstream_ahead_comparison(repo_root, &options.head_ref)
        }
        StrategyId::OnlyUncommitted => resolve_only_uncommitted_comparison(repo_root),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CommitEntry, EMPTY_TREE_HASH, build_commit_scope_comparison, parse_commit_log,
        truncate_subject,
    };
    use crate::model::StrategyId;

    fn entry(short_sha: &str, subject: &str, relative_time: &str) -> CommitEntry {
        CommitEntry {
            short_sha: short_sha.to_string(),
            subject: subject.to_string(),
            relative_time: relative_time.to_string(),
        }
    }

    #[test]
    fn parse_commit_log_reads_tab_separated_fields() {
        let raw = "a1b2c3d\tfeat: add overlay\t2 days ago\n9f8e7d6\tfix: typo\t3 weeks ago\n";

        let commits = parse_commit_log(raw);

        assert_eq!(
            commits,
            vec![
                entry("a1b2c3d", "feat: add overlay", "2 days ago"),
                entry("9f8e7d6", "fix: typo", "3 weeks ago"),
            ]
        );
    }

    #[test]
    fn parse_commit_log_keeps_tabs_inside_subjects() {
        // Subject is the middle field; a tab in it must not shift the time.
        let commits = parse_commit_log("abc1234\tweird\tsubject\t5 hours ago\n");

        assert_eq!(
            commits,
            vec![entry("abc1234", "weird\tsubject", "5 hours ago")]
        );
    }

    #[test]
    fn parse_commit_log_skips_malformed_lines() {
        let commits = parse_commit_log("\nnot-a-commit-line\nabc1234\tok\tnow\n");

        assert_eq!(commits, vec![entry("abc1234", "ok", "now")]);
    }

    #[test]
    fn commit_scope_uses_parent_as_base() {
        let comparison = build_commit_scope_comparison(
            &entry("abc1234", "feat: thing", "1 day ago"),
            "abc1234deadbeef",
            Some("parent00cafe"),
        );

        assert_eq!(comparison.strategy_id, StrategyId::Range);
        assert_eq!(comparison.base_commit, "parent00cafe");
        assert_eq!(comparison.head_commit, "abc1234deadbeef");
        assert_eq!(comparison.base_ref, "abc1234^");
        assert_eq!(comparison.head_ref, "abc1234");
        assert_eq!(comparison.summary, "abc1234 feat: thing");
        assert!(!comparison.includes_uncommitted);
    }

    #[test]
    fn commit_scope_falls_back_to_empty_tree_for_root_commit() {
        let comparison = build_commit_scope_comparison(
            &entry("abc1234", "initial commit", "1 year ago"),
            "abc1234deadbeef",
            None,
        );

        assert_eq!(comparison.base_commit, EMPTY_TREE_HASH);
    }

    #[test]
    fn commit_scope_summary_truncates_long_subjects() {
        let long_subject = "x".repeat(80);
        let comparison = build_commit_scope_comparison(
            &entry("abc1234", &long_subject, "1 day ago"),
            "abc1234deadbeef",
            Some("parent00cafe"),
        );

        let summary_subject = comparison.summary.strip_prefix("abc1234 ").unwrap();
        assert_eq!(summary_subject.chars().count(), 48);
        assert!(summary_subject.ends_with('\u{2026}'));
    }

    #[test]
    fn truncate_subject_keeps_short_values_unchanged() {
        assert_eq!(truncate_subject("short", 48), "short");
    }
}

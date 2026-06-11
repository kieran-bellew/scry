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

    // scry is a strictly read-only viewer, but `git diff`/`git status` will
    // normally take `.git/index.lock` to opportunistically refresh the stat
    // cache. In `--watch` mode that lock write is itself a filesystem event the
    // watcher sees — scry would self-trigger a rebuild on its own diff, and the
    // lock could collide with a real `git commit` running in another terminal.
    // `GIT_OPTIONAL_LOCKS=0` tells git to skip any lock it does not strictly
    // need, and `-c diff.autoRefreshIndex=false` stops `git diff` from writing
    // the refreshed index back. Together they guarantee our own subprocesses
    // never create or touch `index.lock`. These are prepended so an explicit
    // later `-c` in `args` could still override the diff flag if ever needed.
    let mut full_args: Vec<OsString> = vec![
        OsString::from("-c"),
        OsString::from("diff.autoRefreshIndex=false"),
    ];
    full_args.extend(args_vec.iter().cloned());

    let output = Command::new("git")
        .args(&full_args)
        .env("GIT_OPTIONAL_LOCKS", "0")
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
        pathspec: Vec::new(),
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
        pathspec: Vec::new(),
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
        pathspec: Vec::new(),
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
        pathspec: Vec::new(),
    }
}

/// Comparison scoped to a span of commits: `older^..newer`. The diff shows
/// every change introduced by the commits from `older` through `newer`
/// inclusive. `older` is the oldest commit in the span — its parent is the
/// base, so a root `older` (no parent) falls back to git's empty tree.
fn build_commit_range_comparison(
    older: &CommitEntry,
    newer: &CommitEntry,
    head_commit: &str,
    older_parent_commit: Option<&str>,
) -> ResolvedComparison {
    ResolvedComparison {
        strategy_id: StrategyId::Range,
        base_ref: format!("{}^", older.short_sha),
        head_ref: newer.short_sha.clone(),
        base_commit: older_parent_commit.unwrap_or(EMPTY_TREE_HASH).to_string(),
        head_commit: head_commit.to_string(),
        summary: format!(
            "{}..{} {}",
            older.short_sha,
            newer.short_sha,
            truncate_subject(&newer.subject, COMMIT_SUMMARY_SUBJECT_WIDTH)
        ),
        details: vec![
            format!("range: {}^..{}", older.short_sha, newer.short_sha),
            format!("newest: {} {}", newer.short_sha, newer.subject),
            format!("oldest: {} {}", older.short_sha, older.subject),
        ],
        ahead_count: None,
        includes_uncommitted: false,
        pathspec: Vec::new(),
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

/// Resolve a pair of commit entries into an `older^..newer` range comparison.
///
/// The two entries may be passed in any order: this discovers which is the
/// ancestor (older) via `git merge-base --is-ancestor` and bases the diff on
/// the older commit's parent so the range covers every commit from `older`
/// through `newer` inclusive. A root `older` (no parent) diffs from the empty
/// tree. When both entries are the same commit, this is equivalent to a
/// single-commit `parent..commit` scope.
pub(crate) fn resolve_commit_range_comparison(
    repo_root: &Path,
    a: &CommitEntry,
    b: &CommitEntry,
) -> Result<ResolvedComparison> {
    // `a` is an ancestor of `b` ⇒ `a` is older. Otherwise treat `b` as older
    // (covers `b` ancestor-of-`a` and the equal-commit case).
    let a_is_ancestor_of_b = run_git(
        [
            "merge-base",
            "--is-ancestor",
            &format!("{}^{{commit}}", a.short_sha),
            &format!("{}^{{commit}}", b.short_sha),
        ],
        repo_root,
    )
    .is_ok();
    let (older, newer) = if a_is_ancestor_of_b { (a, b) } else { (b, a) };

    let head_commit = run_git_text(
        ["rev-parse", &format!("{}^{{commit}}", newer.short_sha)],
        repo_root,
    )?
    .trim()
    .to_string();
    // Root commits have no parent; rev-parse fails and we diff against the
    // empty tree instead.
    let older_parent_commit = run_git_text(
        ["rev-parse", &format!("{}^^{{commit}}", older.short_sha)],
        repo_root,
    )
    .ok()
    .map(|value| value.trim().to_string());
    Ok(build_commit_range_comparison(
        older,
        newer,
        &head_commit,
        older_parent_commit.as_deref(),
    ))
}

pub(crate) fn resolve_comparison(
    repo_root: &Path,
    options: &CliOptions,
) -> Result<ResolvedComparison> {
    let mut comparison = if options.only_uncommitted {
        resolve_only_uncommitted_comparison(repo_root)?
    } else {
        match options.strategy_id {
            StrategyId::Range => {
                let base_ref = options
                    .base_ref
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("missing base reference for range strategy"))?;
                resolve_range_comparison(repo_root, base_ref, &options.head_ref)?
            }
            StrategyId::UpstreamAhead => {
                resolve_upstream_ahead_comparison(repo_root, &options.head_ref)?
            }
            StrategyId::OnlyUncommitted => resolve_only_uncommitted_comparison(repo_root)?,
        }
    };

    // The CLI pathspec narrows every strategy's diff identically.
    comparison.pathspec = options.pathspec.clone();
    Ok(comparison)
}

#[cfg(test)]
mod tests {
    use super::{
        CommitEntry, EMPTY_TREE_HASH, build_commit_range_comparison, build_commit_scope_comparison,
        parse_commit_log, truncate_subject,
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
    fn commit_range_uses_older_parent_as_base_and_newer_as_head() {
        let older = entry("0lde57", "feat: start", "3 days ago");
        let newer = entry("new3577", "feat: finish", "1 day ago");

        let comparison = build_commit_range_comparison(
            &older,
            &newer,
            "new3577deadbeef",
            Some("0lde57parent00"),
        );

        assert_eq!(comparison.strategy_id, StrategyId::Range);
        assert_eq!(comparison.base_commit, "0lde57parent00");
        assert_eq!(comparison.head_commit, "new3577deadbeef");
        assert_eq!(comparison.base_ref, "0lde57^");
        assert_eq!(comparison.head_ref, "new3577");
        assert_eq!(comparison.summary, "0lde57..new3577 feat: finish");
        assert!(!comparison.includes_uncommitted);
    }

    #[test]
    fn commit_range_falls_back_to_empty_tree_for_root_lower_bound() {
        let older = entry("r007", "initial commit", "1 year ago");
        let newer = entry("new3577", "feat: finish", "1 day ago");

        let comparison = build_commit_range_comparison(&older, &newer, "new3577deadbeef", None);

        assert_eq!(comparison.base_commit, EMPTY_TREE_HASH);
        assert_eq!(comparison.head_commit, "new3577deadbeef");
    }

    #[test]
    fn truncate_subject_keeps_short_values_unchanged() {
        assert_eq!(truncate_subject("short", 48), "short");
    }

    /// Real-git integration tests: each builds a throwaway repo in a tempdir,
    /// runs actual `git` commands, then exercises the real `git.rs` / `diff.rs`
    /// functions against it. Gated behind a `git`-available probe so they skip
    /// cleanly in environments without git on PATH.
    mod integration {
        use std::path::Path;
        use std::process::Command;

        use tempfile::TempDir;

        use super::super::{
            get_repository_root, resolve_commit_comparison, resolve_commit_range_comparison,
            resolve_only_uncommitted_comparison, resolve_range_comparison,
            resolve_upstream_ahead_comparison,
        };
        use crate::diff::{build_file_views, get_diff_file_descriptors};
        use crate::git::get_commits_in_range;
        use crate::model::StrategyId;

        /// True when a `git` binary is on PATH; integration tests no-op otherwise.
        fn git_available() -> bool {
            Command::new("git")
                .arg("--version")
                .output()
                .map(|out| out.status.success())
                .unwrap_or(false)
        }

        /// Run `git <args>` in `cwd`, asserting success. Author/committer
        /// identity is forced via `-c` so commits never depend on the global
        /// git config of whoever runs the suite (determinism requirement).
        fn git(cwd: &Path, args: &[&str]) {
            let status = Command::new("git")
                .args([
                    "-c",
                    "user.email=test@scry.invalid",
                    "-c",
                    "user.name=Scry Test",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "init.defaultBranch=main",
                    "-c",
                    "protocol.file.allow=always",
                ])
                .args(args)
                .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00 +0000")
                .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00 +0000")
                .current_dir(cwd)
                .output()
                .expect("git command should spawn");
            assert!(
                status.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&status.stderr)
            );
        }

        /// Write a file under the repo root, creating parent dirs as needed.
        fn write_file(root: &Path, rel: &str, contents: &str) {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("create parent dir");
            }
            std::fs::write(path, contents).expect("write file");
        }

        /// Create an initialized, empty git repo in a fresh tempdir.
        fn init_repo() -> TempDir {
            let dir = TempDir::new().expect("tempdir");
            git(dir.path(), &["init", "-q"]);
            dir
        }

        // ---- Scenario 1: upstream-ahead resolution -------------------------

        #[test]
        fn upstream_ahead_resolves_diverged_branch() {
            if !git_available() {
                return;
            }
            // Simulate an "origin" by cloning a seed repo, then advancing the
            // clone's branch and the origin so the local branch is both ahead
            // (1 local commit) and behind (1 upstream commit) — diverged.
            let origin = init_repo();
            write_file(origin.path(), "file.txt", "base\n");
            git(origin.path(), &["add", "."]);
            git(origin.path(), &["commit", "-qm", "initial"]);

            let work = TempDir::new().expect("tempdir");
            let work_path = work.path().join("clone");
            git(
                work.path(),
                &[
                    "clone",
                    "-q",
                    origin.path().to_str().unwrap(),
                    work_path.to_str().unwrap(),
                ],
            );

            // Local commit (ahead by 1).
            write_file(&work_path, "local.txt", "local change\n");
            git(&work_path, &["add", "."]);
            git(&work_path, &["commit", "-qm", "local work"]);

            // Advance origin's main (so the clone is behind by 1) and refresh
            // remote-tracking refs without merging.
            write_file(origin.path(), "upstream.txt", "upstream change\n");
            git(origin.path(), &["add", "."]);
            git(origin.path(), &["commit", "-qm", "upstream work"]);
            git(&work_path, &["fetch", "-q", "origin"]);

            let repo_root = get_repository_root(&work_path).expect("repo root");
            let comparison =
                resolve_upstream_ahead_comparison(&repo_root, "HEAD").expect("upstream resolution");

            assert_eq!(comparison.strategy_id, StrategyId::UpstreamAhead);
            assert_eq!(comparison.base_ref, "origin/main");
            // 1 local commit not on upstream, 1 upstream commit not local.
            assert_eq!(comparison.ahead_count, Some(1));
            assert!(
                comparison.details.iter().any(|line| line == "behind: 1"),
                "details should record behind count: {:?}",
                comparison.details
            );
            // The comparison base must be the upstream commit, not HEAD.
            assert_ne!(comparison.base_commit, comparison.head_commit);
        }

        // ---- Scenario 2: renames -------------------------------------------

        #[test]
        fn rename_shows_as_rename_descriptor() {
            if !git_available() {
                return;
            }
            let repo = init_repo();
            let root = repo.path();
            // A file with enough content that git's rename detection fires.
            let body: String = (0..30).map(|n| format!("line {n}\n")).collect();
            write_file(root, "old_name.txt", &body);
            git(root, &["add", "."]);
            git(root, &["commit", "-qm", "add old_name"]);

            git(root, &["mv", "old_name.txt", "new_name.txt"]);
            git(root, &["commit", "-aqm", "rename file"]);

            let repo_root = get_repository_root(root).expect("repo root");
            let comparison = resolve_range_comparison(&repo_root, "HEAD~1", "HEAD").expect("range");
            let descriptors =
                get_diff_file_descriptors(&repo_root, &comparison).expect("descriptors");

            assert_eq!(descriptors.len(), 1, "rename collapses to one descriptor");
            let descriptor = &descriptors[0];
            assert!(
                descriptor.raw_status.starts_with('R'),
                "status should be a rename: {}",
                descriptor.raw_status
            );
            assert_eq!(descriptor.base_path.as_deref(), Some("old_name.txt"));
            assert_eq!(descriptor.head_path.as_deref(), Some("new_name.txt"));
            assert_eq!(descriptor.display_path, "old_name.txt -> new_name.txt");
            // identity_path keys by the new location.
            assert_eq!(descriptor.identity_path(), "new_name.txt");
        }

        // ---- Scenario 2b: pathspec narrows the diff ------------------------

        #[test]
        fn pathspec_limits_descriptors_and_changes_scope_key() {
            if !git_available() {
                return;
            }
            use crate::review::comparison_scope_key;

            let repo = init_repo();
            let root = repo.path();
            write_file(root, "anchor.txt", "anchor\n");
            git(root, &["add", "."]);
            git(root, &["commit", "-qm", "initial"]);

            // Two files changed in one commit; the pathspec should keep only one.
            write_file(root, "src/keep.txt", "keep\n");
            write_file(root, "other/drop.txt", "drop\n");
            git(root, &["add", "."]);
            git(root, &["commit", "-qm", "two files"]);

            let repo_root = get_repository_root(root).expect("repo root");
            let full = resolve_range_comparison(&repo_root, "HEAD~1", "HEAD").expect("range");
            let full_descriptors =
                get_diff_file_descriptors(&repo_root, &full).expect("descriptors");
            assert_eq!(
                full_descriptors.len(),
                2,
                "both files show without a pathspec"
            );

            // Scope to src/ only.
            let mut scoped = full.clone();
            scoped.pathspec = vec!["src/".to_string()];
            let scoped_descriptors =
                get_diff_file_descriptors(&repo_root, &scoped).expect("descriptors");
            assert_eq!(scoped_descriptors.len(), 1, "pathspec narrows to one file");
            assert_eq!(scoped_descriptors[0].display_path, "src/keep.txt");

            // The batched highlight diff (the other git invocation) is scoped too.
            let views = build_file_views(&repo_root, &scoped, &scoped_descriptors);
            assert_eq!(views.len(), 1);
            assert_eq!(views[0].descriptor.display_path, "src/keep.txt");

            // A pathspec-limited view caches under a distinct scope key.
            assert_ne!(
                comparison_scope_key(&full),
                comparison_scope_key(&scoped),
                "pathspec must change the scope key"
            );
        }

        // ---- Scenario 3: untracked files -----------------------------------

        #[test]
        fn untracked_files_appear_in_uncommitted_mode() {
            if !git_available() {
                return;
            }
            let repo = init_repo();
            let root = repo.path();
            write_file(root, "tracked.txt", "tracked\n");
            git(root, &["add", "."]);
            git(root, &["commit", "-qm", "initial"]);

            // One untracked file, one ignored file (must NOT appear).
            write_file(root, "untracked.txt", "brand new\n");
            write_file(root, ".gitignore", "ignored.txt\n");
            write_file(root, "ignored.txt", "should be hidden\n");

            let repo_root = get_repository_root(root).expect("repo root");
            let comparison = resolve_only_uncommitted_comparison(&repo_root).expect("uncommitted");
            assert!(comparison.includes_uncommitted);

            let descriptors =
                get_diff_file_descriptors(&repo_root, &comparison).expect("descriptors");
            let paths: Vec<&str> = descriptors
                .iter()
                .map(|descriptor| descriptor.display_path.as_str())
                .collect();

            // .gitignore is itself untracked here, so it surfaces too; the key
            // assertions are that the untracked file shows and the ignored one
            // does not.
            assert!(
                paths.contains(&"untracked.txt"),
                "untracked file should surface: {paths:?}"
            );
            assert!(
                !paths.contains(&"ignored.txt"),
                "ignored file must be excluded: {paths:?}"
            );
            let untracked = descriptors
                .iter()
                .find(|descriptor| descriptor.display_path == "untracked.txt")
                .unwrap();
            assert_eq!(untracked.raw_status, "??");
            assert_eq!(untracked.base_path, None);
            assert_eq!(untracked.head_path.as_deref(), Some("untracked.txt"));
        }

        // ---- Scenario 4: root commit (no parent) ---------------------------

        #[test]
        fn root_commit_diffs_against_empty_tree() {
            if !git_available() {
                return;
            }
            let repo = init_repo();
            let root = repo.path();
            write_file(root, "first.txt", "alpha\nbeta\n");
            git(root, &["add", "."]);
            git(root, &["commit", "-qm", "root commit"]);

            let repo_root = get_repository_root(root).expect("repo root");
            // Find the single root commit and resolve a commit-scoped comparison.
            let head_commit = String::from_utf8_lossy(
                &Command::new("git")
                    .args(["rev-parse", "HEAD"])
                    .current_dir(&repo_root)
                    .output()
                    .unwrap()
                    .stdout,
            )
            .trim()
            .to_string();
            let commits =
                get_commits_in_range(&repo_root, super::super::EMPTY_TREE_HASH, &head_commit)
                    .expect("commits");
            assert_eq!(commits.len(), 1, "single root commit");

            let comparison =
                resolve_commit_comparison(&repo_root, &commits[0]).expect("commit comparison");
            // Root commit has no parent → base falls back to the empty tree.
            assert_eq!(comparison.base_commit, super::super::EMPTY_TREE_HASH);

            // Building the views must not panic and the whole file shows added.
            let descriptors =
                get_diff_file_descriptors(&repo_root, &comparison).expect("descriptors");
            assert_eq!(descriptors.len(), 1);
            assert_eq!(descriptors[0].raw_status, "A");

            let views = build_file_views(&repo_root, &comparison, &descriptors);
            assert_eq!(views.len(), 1);
            assert_eq!(views[0].right_lines, vec!["alpha", "beta"]);
        }

        // ---- Scenario 4b: commit-range scoping (anchor span) ---------------

        #[test]
        fn commit_range_spans_older_parent_to_newer_regardless_of_order() {
            if !git_available() {
                return;
            }
            // Three commits: c1 (root) -> c2 -> c3. A range from c2..c3 must
            // base on c2's parent (c1) and head at c3, covering both later
            // commits but excluding c1's own additions.
            let repo = init_repo();
            let root = repo.path();
            write_file(root, "f.txt", "one\n");
            git(root, &["add", "."]);
            git(root, &["commit", "-qm", "c1 root"]);
            write_file(root, "f.txt", "one\ntwo\n");
            git(root, &["add", "."]);
            git(root, &["commit", "-qm", "c2 add two"]);
            write_file(root, "f.txt", "one\ntwo\nthree\n");
            git(root, &["add", "."]);
            git(root, &["commit", "-qm", "c3 add three"]);

            let repo_root = get_repository_root(root).expect("repo root");
            // Newest-first: [c3, c2, c1].
            let commits = get_commits_in_range(&repo_root, super::super::EMPTY_TREE_HASH, "HEAD")
                .expect("commits");
            assert_eq!(commits.len(), 3);
            let (c3, c2, c1) = (&commits[0], &commits[1], &commits[2]);

            // Forward order (older, newer) and reversed order must resolve the
            // same base/head — base is c2's parent (c1), head is c3.
            let forward =
                resolve_commit_range_comparison(&repo_root, c2, c3).expect("forward range");
            let reversed =
                resolve_commit_range_comparison(&repo_root, c3, c2).expect("reversed range");
            assert_eq!(forward.base_commit, reversed.base_commit);
            assert_eq!(forward.head_commit, reversed.head_commit);
            assert_eq!(forward.strategy_id, StrategyId::Range);

            // The c2..c3 diff over f.txt adds "two" and "three" on top of c1.
            let descriptors = get_diff_file_descriptors(&repo_root, &forward).expect("descriptors");
            let views = build_file_views(&repo_root, &forward, &descriptors);
            assert_eq!(views.len(), 1);
            assert_eq!(views[0].right_lines, vec!["one", "two", "three"]);

            // A range whose lower bound is the root commit diffs from the empty
            // tree (the whole history shows as added).
            let from_root =
                resolve_commit_range_comparison(&repo_root, c1, c3).expect("root-bound range");
            assert_eq!(from_root.base_commit, super::super::EMPTY_TREE_HASH);
        }

        // ---- Scenario 5: C-quoted paths (special chars / unicode) ----------

        #[test]
        fn c_quoted_paths_round_trip_through_views() {
            if !git_available() {
                return;
            }
            let repo = init_repo();
            let root = repo.path();
            // A filename with a space and a non-ASCII char — git renders these
            // C-quoted (e.g. "sp \303\251ace.txt") in diff headers.
            let weird_name = "sp éace.txt";
            write_file(root, "anchor.txt", "anchor\n");
            git(root, &["add", "anchor.txt"]);
            git(root, &["commit", "-qm", "initial"]);

            write_file(root, weird_name, "weird contents\nsecond line\n");
            git(root, &["add", "--", weird_name]);
            git(root, &["commit", "-qm", "add weird name"]);

            let repo_root = get_repository_root(root).expect("repo root");
            let comparison = resolve_range_comparison(&repo_root, "HEAD~1", "HEAD").expect("range");
            let descriptors =
                get_diff_file_descriptors(&repo_root, &comparison).expect("descriptors");

            // -z output is NOT C-quoted, so the descriptor path is literal.
            let weird = descriptors
                .iter()
                .find(|descriptor| descriptor.display_path == weird_name)
                .unwrap_or_else(|| {
                    panic!(
                        "weird-named file should appear with literal path; got {:?}",
                        descriptors
                            .iter()
                            .map(|d| &d.display_path)
                            .collect::<Vec<_>>()
                    )
                });
            assert_eq!(weird.raw_status, "A");

            // The batched `git diff --unified=0` header DOES C-quote the path;
            // build_file_views must still attribute the hunk to it. The added
            // lines must be marked, proving the C-quoted header parsed back to
            // the same key.
            let views = build_file_views(&repo_root, &comparison, &descriptors);
            let view = views
                .iter()
                .find(|view| view.descriptor.display_path == weird_name)
                .expect("view for weird-named file");
            assert_eq!(view.right_lines, vec!["weird contents", "second line"]);
            assert!(
                !view.right_added_line_indexes.is_empty(),
                "added lines should be highlighted for the C-quoted path"
            );
        }
    }
}

//! TUI lifecycle and the event loop.
//!
//! `ReviewSession` owns the file views, the current/original comparisons, the
//! scope flag, the review/note stores, the highlight cache, and the
//! `AppState`. Its `run` method polls crossterm events (dispatching to `app`),
//! drives the debounced filesystem watcher, refreshes file views, re-resolves
//! the comparison when refs move during watch, applies commit-scope changes,
//! and copies text to the clipboard (native tool with an OSC 52 fallback).

use std::cell::RefCell;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use base64::Engine;
use crossterm::{
    cursor::{Hide, Show},
    event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use notify::{EventKind, RecursiveMode, Watcher};
use ratatui::{
    Terminal,
    backend::{Backend, CrosstermBackend},
    text::Text,
    widgets::{Clear, Paragraph},
};

use crate::{
    app::{AppState, CommitListItem, Effect, ViewPrefs, handle_keypress, handle_mouse},
    config::{Action, KeyBindings},
    git::{get_commits_in_range, get_recent_commits, resolve_commit_comparison},
    highlight::HighlightCache,
    model::{DiffFileView, LineNumber, ResolvedComparison},
    note::NoteStore,
    render::{RenderCtx, render_empty_state, render_frame},
    review::ReviewStore,
    session::SessionStore,
};

/// How long the event loop waits for terminal input before checking for
/// pending filesystem changes.
const EVENT_POLL_INTERVAL_MS: u64 = 200;
/// Base quiet period after the last filesystem event before the diff is
/// rebuilt, so bursts of writes (saves, branch switches, agents) trigger one
/// refresh. This is the floor of the exponential backoff window.
const WATCH_DEBOUNCE_BASE_MS: u64 = 400;
/// Ceiling for the exponential backoff window: a repeatedly-failing rebuild
/// (e.g. a long-held `index.lock`) backs off to roughly this before retrying.
const WATCH_DEBOUNCE_MAX_MS: u64 = 30_000;

pub(crate) type RebuildFileViews<'a> =
    dyn Fn(&ResolvedComparison) -> Result<Vec<DiffFileView>> + 'a;
pub(crate) type ReresolveComparison<'a> = dyn Fn() -> Result<ResolvedComparison> + 'a;

/// Owns the full event-loop state: the file views, the active and original
/// comparisons, the scope flag, the review/note stores, the highlight cache,
/// and the [`AppState`]. Borrowed collaborators (terminal, keybindings, the
/// rebuild/re-resolve closures, the change receiver, the repo root) are held
/// by reference for the session's lifetime. `run` drives the loop; the former
/// `run_event_loop`/`draw_app`/`refresh_files`/`apply_comparison_scope`
/// free functions are now its methods.
struct ReviewSession<'a, B: Backend> {
    terminal: &'a mut Terminal<B>,
    files: Vec<DiffFileView>,
    current_comparison: ResolvedComparison,
    original_comparison: ResolvedComparison,
    commit_scoped: bool,
    /// Previously applied scopes, newest last — backspace/- pops back through
    /// them like a browser history.
    scope_history: Vec<(ResolvedComparison, bool)>,
    review_store: ReviewStore,
    note_store: NoteStore,
    /// Per-scope UI position (current file + scroll), restored on reopen and
    /// saved on exit. Re-keyed when the comparison scope changes.
    session_store: SessionStore,
    keybindings: &'a KeyBindings,
    rebuild: &'a RebuildFileViews<'a>,
    reresolve: &'a ReresolveComparison<'a>,
    change_receiver: Option<&'a Receiver<()>>,
    repo_root: &'a Path,
    watching: bool,
    highlight_cache: RefCell<HighlightCache>,
    app: AppState,
}

/// Most recent commits offered when the comparison range itself is empty.
const RECENT_COMMITS_LIMIT: usize = 50;

/// Overlay rows for the original comparison range. The synthetic restore
/// entry appears when the original comparison includes uncommitted changes
/// ("working tree") or when the view is currently narrowed to one commit
/// ("full range") — without it a scoped view would have no way back.
fn build_commit_overlay_items(
    repo_root: &Path,
    original: &ResolvedComparison,
    commit_scoped: bool,
) -> Result<Vec<CommitListItem>> {
    let mut commits =
        get_commits_in_range(repo_root, &original.base_commit, &original.head_commit)?;
    // An --only-uncommitted comparison is HEAD..HEAD, so its range holds no
    // commits and the overlay would show only the restore entry. Fall back to
    // recent history from HEAD so `b` always offers something to scope into.
    if commits.is_empty() {
        commits = get_recent_commits(repo_root, &original.head_commit, RECENT_COMMITS_LIMIT)?;
    }
    let mut items = Vec::with_capacity(commits.len() + 1);
    if original.includes_uncommitted || commit_scoped {
        let label = if original.includes_uncommitted {
            format!("working tree \u{2014} {}", original.summary)
        } else {
            format!("full range \u{2014} {}", original.summary)
        };
        items.push(CommitListItem::Original { label });
    }
    items.extend(commits.into_iter().map(CommitListItem::Commit));
    Ok(items)
}

/// Whether a filesystem change at `path` should trigger a diff refresh.
///
/// Working-tree edits always count; inside `.git` only ref-moving paths
/// (`refs/`, `logs/`, `HEAD`, `packed-refs`) count, and scry's own state writes
/// under `.git/scry` never do. Without the ref-move case, committing the working
/// tree changes nothing on disk we watch, so an `--only-uncommitted` view would
/// never clear after a commit; ignoring object/index churn keeps a review mark
/// or a background gc from spinning the refresh loop.
fn watch_path_is_relevant(path: &Path, git_dir: &Path) -> bool {
    if path.starts_with(git_dir.join("scry")) {
        return false;
    }
    if !path.starts_with(git_dir) {
        return true; // a working-tree file changed
    }
    // Inside .git: only ref-moving paths matter.
    let name = path.file_name().and_then(|name| name.to_str());
    path.starts_with(git_dir.join("refs"))
        || path.starts_with(git_dir.join("logs"))
        || matches!(name, Some("HEAD" | "packed-refs"))
}

/// Whether the resolved base/head commits differ between two comparisons — i.e.
/// refs moved (branch switch, new commit, reset) and the diff must be rebuilt
/// against the fresh range rather than the one resolved at startup.
fn refs_moved(current: &ResolvedComparison, fresh: &ResolvedComparison) -> bool {
    current.base_commit != fresh.base_commit || current.head_commit != fresh.head_commit
}

fn start_change_watcher(root: &Path) -> Result<(notify::RecommendedWatcher, Receiver<()>)> {
    let (sender, receiver) = mpsc::channel();
    let git_dir = root.join(".git");
    let mut watcher = notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
        let Ok(event) = result else {
            return;
        };
        if matches!(event.kind, EventKind::Access(_)) {
            return;
        }
        let relevant = event
            .paths
            .iter()
            .any(|path| watch_path_is_relevant(path, &git_dir));
        if relevant {
            let _ = sender.send(());
        }
    })
    .context("failed to create filesystem watcher")?;
    watcher
        .watch(root, RecursiveMode::Recursive)
        .context("failed to watch repository for changes")?;
    Ok((watcher, receiver))
}

/// GUI editors that accept a `--goto path:line` style jump.
const GOTO_EDITORS: &[&str] = &[
    "cursor",
    "code",
    "code-insiders",
    "codium",
    "windsurf",
    "zed",
];

/// Open `path` at `line` in the user's editor. The editor value may contain
/// arguments (e.g. EDITOR="cursor -w -n"); the first token is the program.
/// Only GUI editors are spawned (a terminal editor would fight the TUI for
/// the screen); unknown editors get the plain path. Returns a status notice.
fn open_in_editor(repo_root: &Path, path: &str, line: LineNumber) -> String {
    let editor = std::env::var("SCRY_EDITOR")
        .or_else(|_| std::env::var("VISUAL"))
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "code".to_string());
    let mut tokens = editor.split_whitespace();
    let Some(program) = tokens.next() else {
        return "open failed: empty editor command".to_string();
    };
    let editor_args: Vec<&str> = tokens.collect();
    let editor_name = std::path::Path::new(program)
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| program.to_string());

    let absolute = repo_root.join(path);
    let mut command = std::process::Command::new(program);
    command.args(&editor_args);
    if GOTO_EDITORS.contains(&editor_name.as_str()) && editor_name != "zed" {
        command
            .arg("--goto")
            .arg(format!("{}:{line}", absolute.display()));
    } else if editor_name == "zed" || editor_name == "subl" {
        command.arg(format!("{}:{line}", absolute.display()));
    } else {
        command.arg(&absolute);
    }
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    match command.spawn() {
        Ok(_) => format!("opened {path}:{line} in {editor_name}"),
        Err(error) => format!("open failed: {editor_name}: {error}"),
    }
}

/// Copy text to the system clipboard. Prefers a native helper (pbcopy,
/// wl-copy, xclip) and always also emits OSC 52, which covers SSH sessions
/// and terminals without a helper. Returns a status notice.
fn copy_to_clipboard(text: &str) -> String {
    let helper = [
        ("pbcopy", Vec::<&str>::new()),
        ("wl-copy", Vec::new()),
        ("xclip", vec!["-selection", "clipboard"]),
    ]
    .into_iter()
    .find_map(|(program, args)| {
        let mut child = std::process::Command::new(program)
            .args(&args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        // Scope the stdin handle so it is dropped (EOF) before wait();
        // helpers like pbcopy read until EOF and would deadlock the event
        // loop otherwise. On any failure, kill and reap the child instead of
        // leaking a zombie and falling through to spawn a second helper.
        let write_ok = match child.stdin.take() {
            Some(mut stdin) => stdin.write_all(text.as_bytes()).is_ok(),
            None => false,
        };
        if !write_ok {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        child
            .wait()
            .ok()
            .filter(|status| status.success())
            .map(|_| program)
    });

    let encoded = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    let mut stdout = io::stdout();
    let _ = write!(stdout, "\x1b]52;c;{encoded}\x07");
    let _ = stdout.flush();

    match helper {
        Some(program) => format!("copied {text} ({program})"),
        None => format!("copied {text} (osc52)"),
    }
}

impl<'a, B: Backend> ReviewSession<'a, B>
where
    // ratatui 0.30 makes Backend::Error a generic associated type; bound it so
    // `terminal.draw(...)?` / `terminal.size()?` propagate into anyhow::Result.
    B::Error: std::error::Error + Send + Sync + 'static,
{
    /// Drive the event loop: poll input, dispatch to `app`, run the debounced
    /// watcher, re-resolve/refresh on ref movement, and redraw as needed.
    fn run(&mut self) -> Result<()> {
        self.draw()?;

        let mut pending_change_at: Option<Instant> = None;
        // Exponential backoff window for watch rebuilds: starts at the base,
        // doubles (capped) after each failed rebuild, resets to base on success.
        let mut debounce_ms = WATCH_DEBOUNCE_BASE_MS;
        loop {
            let mut needs_redraw = false;
            let mut refresh_requested = false;
            let mut watch_triggered = false;
            // A keyboard-initiated refresh (R) forces a re-apply even when
            // content hashes match, so the user always gets a fresh diff.
            let mut force_refresh = false;

            if event::poll(Duration::from_millis(EVENT_POLL_INTERVAL_MS))
                .context("failed to poll terminal events")?
            {
                match event::read().context("failed to read terminal event")? {
                    Event::Key(key) => {
                        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
                            continue;
                        }

                        let (_, rows) =
                            crossterm::terminal::size().context("failed to read terminal size")?;
                        let effect = handle_keypress(
                            key,
                            &self.files,
                            &mut self.app,
                            rows,
                            self.keybindings,
                        );
                        needs_redraw = true;
                        match effect {
                            Effect::None => {}
                            Effect::Quit => {
                                self.save_session();
                                break;
                            }
                            Effect::Refresh => {
                                refresh_requested = true;
                                force_refresh = true;
                            }
                            Effect::ReviewToggled(file_index, reviewed) => {
                                self.review_store.set_reviewed(
                                    &self.files[file_index].review_key,
                                    self.files[file_index].descriptor.identity_path(),
                                    reviewed,
                                );
                                self.review_store.persist()?;
                                let flags =
                                    self.review_store.changed_since_review_flags(&self.files);
                                self.app.set_changed_since_review(flags);
                            }
                            Effect::OpenEditor(path, line) => {
                                let notice = open_in_editor(self.repo_root, &path, line);
                                self.app.push_log(notice.clone());
                                self.app.notice = Some(notice);
                            }
                            Effect::CopyPath(path) => {
                                let notice = copy_to_clipboard(&path);
                                self.app.push_log(notice.clone());
                                self.app.notice = Some(notice);
                            }
                            Effect::CopyDiff(label, text) => {
                                // copy_to_clipboard echoes the copied text in its
                                // notice (fine for a path); a multi-line diff would
                                // be unreadable, so report by label + line count.
                                let lines = text.lines().count();
                                let _ = copy_to_clipboard(&text);
                                let notice = format!("copied {label} ({lines} lines)");
                                self.app.push_log(notice.clone());
                                self.app.notice = Some(notice);
                            }
                            Effect::AddNote(path, line, text) => {
                                self.note_store.add(&path, line, &text);
                                self.note_store.persist()?;
                                let notice = format!("note added at {path}:{line}");
                                self.app.push_log(notice.clone());
                                self.app.notice = Some(notice);
                            }
                            Effect::ExportNotes => {
                                let notice = if self.note_store.is_empty() {
                                    "no notes to export".to_string()
                                } else {
                                    let copied = copy_to_clipboard(&self.note_store.export_text());
                                    format!(
                                        "exported {} note(s): {}",
                                        self.note_store.count(),
                                        copied
                                    )
                                };
                                self.app.push_log(notice.clone());
                                self.app.notice = Some(notice);
                            }
                            Effect::BrowseCommits => {
                                match build_commit_overlay_items(
                                    self.repo_root,
                                    &self.original_comparison,
                                    self.commit_scoped,
                                ) {
                                    Ok(items) if !items.is_empty() => {
                                        self.app.open_commit_overlay(items)
                                    }
                                    Ok(_) => {
                                        self.app.notice =
                                            Some("no commits in comparison range".to_string());
                                    }
                                    Err(error) => {
                                        let notice = format!("commit list failed: {error:#}");
                                        self.app.push_log(notice.clone());
                                        self.app.notice = Some(notice);
                                    }
                                }
                            }
                            Effect::PickCommit(picked) => self.apply_commit_pick(picked),
                            Effect::ScopeBack => self.scope_back(),
                        }
                    }
                    Event::Mouse(mouse) => {
                        let (columns, rows) =
                            crossterm::terminal::size().context("failed to read terminal size")?;
                        // A click on a commit row in the overlay picks it.
                        if let Effect::PickCommit(picked) =
                            handle_mouse(mouse, &self.files, &mut self.app, columns, rows)
                        {
                            self.apply_commit_pick(picked);
                        }
                        needs_redraw = true;
                    }
                    Event::Resize(_, _) => {
                        needs_redraw = true;
                    }
                    Event::FocusGained | Event::FocusLost | Event::Paste(_) => {}
                }
            }

            if let Some(receiver) = self.change_receiver {
                let mut saw_change = false;
                while receiver.try_recv().is_ok() {
                    saw_change = true;
                }
                if saw_change {
                    pending_change_at = Some(Instant::now());
                }
            }

            if let Some(changed_at) = pending_change_at
                && changed_at.elapsed() >= Duration::from_millis(debounce_ms)
            {
                pending_change_at = None;
                // A historical commit cannot change on disk: watch-triggered
                // rebuilds are dropped while scoped (manual refresh still works).
                if !self.commit_scoped {
                    refresh_requested = true;
                    watch_triggered = true;
                }
            }

            // Watch refreshes re-resolve the comparison first: a branch switch,
            // a new commit, or a reset moves the refs, and rebuilding against
            // the startup commits would silently diff the wrong thing.
            let mut refs_did_move = false;
            if refresh_requested
                && watch_triggered
                && !self.commit_scoped
                && let Ok(fresh) = (self.reresolve)()
                && refs_moved(&self.current_comparison, &fresh)
            {
                // Adopt the fresh comparison and reload its scope-keyed stores
                // (best-effort). The refresh below rebuilds against it —
                // including clearing to an empty diff once every change has been
                // committed in an `--only-uncommitted` view, which the old
                // scope-apply path refused to do (its empty-result guard left
                // the stale diff up).
                if let Ok(store) = ReviewStore::load(self.repo_root, &fresh) {
                    self.review_store = store;
                }
                if let Ok(store) = NoteStore::load(self.repo_root, &fresh) {
                    self.note_store = store;
                }
                // Re-key the session store so a later quit saves under the new
                // scope. Position is carried by the refresh below (path match),
                // so no restore here.
                self.session_store = SessionStore::load(self.repo_root, &fresh);
                self.app
                    .push_log(format!("refs moved — re-resolved: {}", fresh.summary));
                self.current_comparison = fresh;
                self.highlight_cache.borrow_mut().invalidate();
                refs_did_move = true;
            }

            if refresh_requested {
                // Surface the in-flight rebuild so a slow refresh doesn't look
                // like a hang. Drawn immediately (the rebuild blocks the loop).
                self.app.notice = Some("rebuilding…".to_string());
                self.draw()?;
                match self.refresh(force_refresh || refs_did_move) {
                    Ok(true) => {
                        // Files are identified by index in the cache, and a
                        // rebuild can reshuffle every index — drop the cache.
                        self.highlight_cache.borrow_mut().invalidate();
                        let count = self.files.len();
                        self.app
                            .push_log(format!("refreshed: {count} file(s) in diff"));
                        self.app.notice = None;
                        debounce_ms = WATCH_DEBOUNCE_BASE_MS;
                        needs_redraw = true;
                    }
                    Ok(false) => {
                        // No content change — clear the rebuilding notice and
                        // reset backoff (the watch is healthy).
                        self.app.notice = None;
                        debounce_ms = WATCH_DEBOUNCE_BASE_MS;
                        needs_redraw = true;
                    }
                    // Transient failures (e.g. git index.lock mid-commit) keep
                    // the current view. Surface the failure to the footer notice
                    // (not just the closed log), back off exponentially, and
                    // re-arm the debounce window to retry.
                    Err(error) => {
                        let notice = format!("refresh failed (retrying): {error:#}");
                        self.app.push_log(notice.clone());
                        self.app.notice = Some(notice);
                        debounce_ms = (debounce_ms * 2).min(WATCH_DEBOUNCE_MAX_MS);
                        needs_redraw = true;
                        pending_change_at = Some(Instant::now());
                    }
                }
            }

            if needs_redraw {
                self.draw()?;
            }
        }

        Ok(())
    }

    /// Resolve and apply a commit-overlay pick, narrowing the scope to a single
    /// commit or restoring the original comparison. Logs and bails on failure.
    fn apply_commit_pick(&mut self, picked: CommitListItem) {
        let target = match &picked {
            CommitListItem::Original { .. } => Ok((self.original_comparison.clone(), false)),
            CommitListItem::Commit(entry) => resolve_commit_comparison(self.repo_root, entry)
                .map(|comparison| (comparison, true)),
        };
        let (new_comparison, scoped) = match target {
            Ok(value) => value,
            Err(error) => {
                let notice = format!("scope switch failed: {error:#}");
                self.app.push_log(notice.clone());
                self.app.notice = Some(notice);
                return;
            }
        };
        // Restoring the original may land on a clean tree (the empty state
        // handles it); scoping into a commit still refuses an empty diff.
        let allow_empty = !scoped;
        match self.apply_scope(&new_comparison, allow_empty) {
            Ok(true) => {
                // Remember where we were so backspace/- can return to it.
                self.scope_history
                    .push((self.current_comparison.clone(), self.commit_scoped));
                self.commit_scoped = scoped;
                self.current_comparison = new_comparison;
                // New file set: cached styled ranges are index-keyed, now stale.
                self.highlight_cache.borrow_mut().invalidate();
                self.app
                    .push_log(format!("scope: {}", self.current_comparison.summary));
            }
            Ok(false) => {
                self.app.notice = Some(format!("no changed files in {}", new_comparison.summary));
            }
            Err(error) => {
                let notice = format!("scope switch failed: {error:#}");
                self.app.push_log(notice.clone());
                self.app.notice = Some(notice);
            }
        }
    }

    /// Pop the scope history and return to the previously selected comparison
    /// (browser-back semantics for `b` commit scoping).
    fn scope_back(&mut self) {
        let Some((previous, scoped)) = self.scope_history.pop() else {
            self.app.notice = Some("no previous scope".to_string());
            return;
        };
        match self.apply_scope(&previous, true) {
            Ok(_) => {
                self.commit_scoped = scoped;
                self.current_comparison = previous;
                self.highlight_cache.borrow_mut().invalidate();
                self.app.push_log(format!(
                    "scope: back to {}",
                    self.current_comparison.summary
                ));
            }
            Err(error) => {
                // Restore the entry so a transient failure isn't destructive.
                self.scope_history.push((previous, scoped));
                let notice = format!("scope back failed: {error:#}");
                self.app.push_log(notice.clone());
                self.app.notice = Some(notice);
            }
        }
    }

    /// Render the current frame, or a placeholder when there are no changes.
    fn draw(&mut self) -> Result<()> {
        if self.files.is_empty() {
            let size = self.terminal.size()?;
            // With nothing to diff, offer recent history to review. Reuse the
            // commit-overlay state so the existing Modal::Commits navigation /
            // Enter-to-scope path works (it runs before the empty-files guard
            // in handle_keypress). Open it once; it persists across frames.
            if self.app.commit_overlay_view().is_none()
                && let Ok(commits) =
                    get_recent_commits(self.repo_root, &self.original_comparison.head_commit, 50)
                && !commits.is_empty()
            {
                self.app
                    .open_commit_overlay(commits.into_iter().map(CommitListItem::Commit).collect());
            }
            let refresh_label = self.keybindings.primary_label_for_action(Action::Refresh);
            let quit_label = self.keybindings.primary_label_for_action(Action::Quit);
            let lines = render_empty_state(
                &self.current_comparison.summary,
                self.watching,
                &refresh_label,
                &quit_label,
                self.app.commit_overlay_view(),
                size.width as usize,
                size.height as usize,
            );
            let text = Text::from(lines);
            self.terminal.draw(move |frame| {
                let area = frame.area();
                frame.render_widget(Clear, area);
                frame.render_widget(Paragraph::new(text), area);
            })?;
            return Ok(());
        }

        let size = self.terminal.size()?;
        let noted_lines = self
            .note_store
            .noted_lines_for_file(self.files[self.app.file_index].descriptor.identity_path());
        let ctx = RenderCtx {
            comparison: &self.current_comparison,
            keybindings: self.keybindings,
            highlight_cache: &self.highlight_cache,
            noted_lines: &noted_lines,
            columns: size.width,
            rows: size.height,
            watching: self.watching,
            commit_scoped: self.commit_scoped,
        };
        let render_output = render_frame(&self.app, &self.files, &ctx);

        self.app.scroll_offset = self.app.scroll_offset.min(render_output.max_scroll);
        self.app
            .set_current_offsets(render_output.clamped_pane_offsets);

        let text = Text::from(render_output.lines);
        // No Clear here: every rendered line is padded to full width, and Clear
        // would invalidate the whole buffer each frame, defeating ratatui's
        // cell diffing (a real TTY-bandwidth tax over SSH).
        self.terminal.draw(move |frame| {
            let area = frame.area();
            frame.render_widget(Paragraph::new(text), area);
        })?;

        Ok(())
    }

    /// Persist the current file + scroll position for this scope (best-effort;
    /// see [`SessionStore::save`]). Called on quit so reopening restores it.
    fn save_session(&mut self) {
        let current_file = self
            .files
            .get(self.app.file_index)
            .map(|file| file.descriptor.display_path.as_str());
        self.session_store
            .save(current_file, self.app.scroll_offset);
    }

    /// Rebuild the diff and carry the previous position into the new state.
    /// Returns false when the rebuilt views are identical to the current ones
    /// (review keys hash file content), so callers can skip the redraw.
    fn refresh(&mut self, force: bool) -> Result<bool> {
        let new_files = (self.rebuild)(&self.current_comparison)?;

        // force: a manual refresh (R) rebuilds even when review keys (content
        // hashes) match, so the user always gets a fresh diff on demand.
        let unchanged = !force
            && new_files.len() == self.files.len()
            && new_files
                .iter()
                .zip(self.files.iter())
                .all(|(new, old)| new.review_key == old.review_key);
        if unchanged {
            return Ok(false);
        }

        let current_path = self
            .files
            .get(self.app.file_index)
            .map(|file| file.descriptor.display_path.clone());
        let reviewed = self.review_store.reviewed_flags_for_files(&new_files);
        self.app = AppState::rebuilt(&self.app, &new_files, reviewed, current_path.as_deref());
        let flags = self.review_store.changed_since_review_flags(&new_files);
        self.app.set_changed_since_review(flags);
        self.files = new_files;
        Ok(true)
    }

    /// Re-scope the review to `new_comparison`: rebuild the file views, reload
    /// the comparison-keyed review and note stores, and reset the app state
    /// (preserving view prefs via `AppState::rebuilt`). Unless `allow_empty`,
    /// returns false — leaving everything untouched — when the new scope has no
    /// changed files, so scoping *into* an empty commit is refused; going back
    /// or restoring passes `allow_empty` because the empty state (banner +
    /// recent-commit picker) handles a clean tree gracefully.
    fn apply_scope(
        &mut self,
        new_comparison: &ResolvedComparison,
        allow_empty: bool,
    ) -> Result<bool> {
        let new_files = (self.rebuild)(new_comparison)?;
        if new_files.is_empty() && !allow_empty {
            return Ok(false);
        }
        // Persist the outgoing scope's position before re-keying the session
        // store to the new scope, then restore that scope's saved position.
        self.save_session();
        self.review_store = ReviewStore::load(self.repo_root, new_comparison)?;
        self.note_store = NoteStore::load(self.repo_root, new_comparison)?;
        self.session_store = SessionStore::load(self.repo_root, new_comparison);
        let reviewed = self.review_store.reviewed_flags_for_files(&new_files);
        self.app = AppState::rebuilt(&self.app, &new_files, reviewed, None);
        let flags = self.review_store.changed_since_review_flags(&new_files);
        self.app.set_changed_since_review(flags);
        self.files = new_files;
        restore_session_position(&mut self.app, &self.files, self.session_store.state());
        Ok(true)
    }
}

/// Everything `start_interactive_review` needs to launch: the initial file
/// views, the resolved comparison, the review/note stores, keybindings, the
/// repo root, the optional watch root, the rebuild/re-resolve closures, and the
/// view preferences. Bundled so the entry point takes one argument.
pub(crate) struct InteractiveReview<'a> {
    pub(crate) files: Vec<DiffFileView>,
    pub(crate) comparison: &'a ResolvedComparison,
    pub(crate) review_store: ReviewStore,
    pub(crate) note_store: NoteStore,
    pub(crate) keybindings: KeyBindings,
    pub(crate) repo_root: &'a Path,
    pub(crate) watch_root: Option<PathBuf>,
    pub(crate) rebuild: &'a RebuildFileViews<'a>,
    pub(crate) reresolve: &'a ReresolveComparison<'a>,
    pub(crate) prefs: ViewPrefs,
}

/// Apply a saved [`SessionState`](crate::session::SessionState) to fresh app
/// state: select the previously-viewed file (matched by display path) and
/// carry its scroll offset. A no-op when nothing was saved or the file is gone,
/// so the caller's default first-change position stands.
fn restore_session_position(
    app: &mut AppState,
    files: &[DiffFileView],
    state: &crate::session::SessionState,
) {
    let Some(saved_path) = state.current_file.as_deref() else {
        return;
    };
    if let Some(index) = files
        .iter()
        .position(|file| file.descriptor.display_path == saved_path)
    {
        app.file_index = index;
        app.scroll_offset = state.scroll_offset;
    }
}

pub(crate) fn start_interactive_review(review: InteractiveReview<'_>) -> Result<()> {
    let InteractiveReview {
        files,
        comparison,
        review_store,
        note_store,
        keybindings,
        repo_root,
        watch_root,
        rebuild,
        reresolve,
        prefs,
    } = review;
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("Interactive TTY is required to run scry");
    }

    // Keep the watcher alive for the lifetime of the event loop.
    let watcher_and_receiver = match watch_root {
        Some(root) => Some(start_change_watcher(&root)?),
        None => None,
    };
    let change_receiver = watcher_and_receiver.as_ref().map(|(_, receiver)| receiver);

    enable_raw_mode().context("failed to enable raw mode")?;

    let mut stdout = io::stdout();
    if let Err(error) = execute!(stdout, EnterAlternateScreen, EnableMouseCapture, Hide) {
        let _ = disable_raw_mode();
        return Err(error).context("failed to initialize terminal UI");
    }

    // Restore the terminal if a panic unwinds the event loop, so the user is
    // not dropped back to a shell with raw mode + the alternate screen still
    // active and the cursor hidden. The previous hook still runs afterwards,
    // so the panic message is preserved.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            Show,
            DisableMouseCapture,
            LeaveAlternateScreen
        );
        default_hook(info);
    }));

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = match Terminal::new(backend) {
        Ok(terminal) => terminal,
        Err(error) => {
            let _ = disable_raw_mode();
            let mut cleanup_stdout = io::stdout();
            let _ = execute!(
                cleanup_stdout,
                Show,
                DisableMouseCapture,
                LeaveAlternateScreen
            );
            return Err(error).context("failed to build terminal backend");
        }
    };

    // Scoped so the session (and its &mut terminal borrow) drops before the
    // teardown below reclaims the terminal.
    let run_result = {
        let initial_reviewed = review_store.reviewed_flags_for_files(&files);
        let mut app = AppState::new(files.len(), initial_reviewed, prefs.view_mode);
        app.prefs = prefs;
        app.set_changed_since_review(review_store.changed_since_review_flags(&files));
        app.scroll_to_first_change(&files);

        // Restore the last-viewed file + scroll for this comparison scope. The
        // file is matched by display path so a reordered/renamed diff that no
        // longer contains it falls back to the first-change position above.
        let session_store = SessionStore::load(repo_root, comparison);
        restore_session_position(&mut app, &files, session_store.state());

        let mut session = ReviewSession {
            terminal: &mut terminal,
            watching: change_receiver.is_some(),
            files,
            original_comparison: comparison.clone(),
            current_comparison: comparison.clone(),
            commit_scoped: false,
            scope_history: Vec::new(),
            review_store,
            note_store,
            session_store,
            keybindings: &keybindings,
            rebuild,
            reresolve,
            change_receiver,
            repo_root,
            highlight_cache: RefCell::new(HighlightCache::new()),
            app,
        };
        session.run()
    };

    let mut restore_error: Option<anyhow::Error> = None;
    if let Err(error) = disable_raw_mode() {
        restore_error = Some(error.into());
    }
    if let Err(error) = execute!(
        terminal.backend_mut(),
        Show,
        DisableMouseCapture,
        LeaveAlternateScreen
    ) && restore_error.is_none()
    {
        restore_error = Some(error.into());
    }
    if let Err(error) = terminal.show_cursor()
        && restore_error.is_none()
    {
        restore_error = Some(error.into());
    }

    if let Some(error) = restore_error {
        return Err(error).context("failed to restore terminal state");
    }

    run_result
}

#[cfg(test)]
mod tests {
    use super::{refs_moved, watch_path_is_relevant};
    use crate::model::{ResolvedComparison, StrategyId};
    use std::path::{Path, PathBuf};

    fn git_dir() -> PathBuf {
        PathBuf::from("/repo/.git")
    }

    fn comparison(base: &str, head: &str) -> ResolvedComparison {
        ResolvedComparison {
            strategy_id: StrategyId::Range,
            base_ref: "main".to_string(),
            head_ref: "HEAD".to_string(),
            base_commit: base.to_string(),
            head_commit: head.to_string(),
            summary: "main..HEAD".to_string(),
            details: Vec::new(),
            ahead_count: None,
            includes_uncommitted: false,
            pathspec: Vec::new(),
        }
    }

    #[test]
    fn watch_relevant_for_working_tree_and_ref_moves() {
        let git = git_dir();
        assert!(watch_path_is_relevant(Path::new("/repo/src/main.rs"), &git));
        assert!(watch_path_is_relevant(
            Path::new("/repo/.git/refs/heads/x"),
            &git
        ));
        assert!(watch_path_is_relevant(
            Path::new("/repo/.git/logs/HEAD"),
            &git
        ));
        assert!(watch_path_is_relevant(Path::new("/repo/.git/HEAD"), &git));
        assert!(watch_path_is_relevant(
            Path::new("/repo/.git/packed-refs"),
            &git
        ));
    }

    #[test]
    fn watch_irrelevant_for_scry_state_and_object_churn() {
        let git = git_dir();
        assert!(!watch_path_is_relevant(
            Path::new("/repo/.git/scry/reviewed/y"),
            &git
        ));
        assert!(!watch_path_is_relevant(Path::new("/repo/.git/index"), &git));
        assert!(!watch_path_is_relevant(
            Path::new("/repo/.git/objects/ab/cd"),
            &git
        ));
    }

    #[test]
    fn refs_moved_detects_base_and_head_drift() {
        assert!(!refs_moved(
            &comparison("aaa", "bbb"),
            &comparison("aaa", "bbb")
        ));
        assert!(refs_moved(
            &comparison("aaa", "bbb"),
            &comparison("aaa", "ccc")
        ));
        assert!(refs_moved(
            &comparison("aaa", "bbb"),
            &comparison("zzz", "bbb")
        ));
    }
}

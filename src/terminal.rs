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
    coords::DisplayRow,
    git::{
        get_commits_in_range, get_recent_commits, resolve_commit_comparison,
        resolve_commit_range_comparison,
    },
    highlight::HighlightCache,
    model::{DiffFileView, LineNumber, ResolvedComparison},
    note::NoteStore,
    render::{RenderCtx, render_empty_state, render_frame},
    review::{ReviewStore, get_git_common_dir, get_git_dir},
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
/// Maximum time a watch rebuild is deferred while `.git/index.lock` exists. A
/// commit clears the lock in well under a second, so a lock still present after
/// this long is almost certainly stale (a crashed git, an abandoned rebase) —
/// fire the rebuild anyway rather than wedging the refresh forever.
const INDEX_LOCK_DEFER_TIMEOUT_MS: u64 = 10_000;

// `Send + Sync` so the worker thread (see `ReviewSession::run`) can borrow these
// closures across a `std::thread::scope`. A shared `&dyn Fn` is `Send` only when
// the closure is `Sync`; the rebuild work itself runs on the worker, so the
// closure must be `Send` too. The closures built in `lib.rs` capture only a
// `PathBuf`, so they satisfy both bounds without changes there.
pub(crate) type RebuildFileViews<'a> =
    dyn Fn(&ResolvedComparison) -> Result<Vec<DiffFileView>> + Send + Sync + 'a;
pub(crate) type ReresolveComparison<'a> = dyn Fn() -> Result<ResolvedComparison> + Send + Sync + 'a;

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
    change_receiver: Option<&'a Receiver<WatchSignal>>,
    repo_root: &'a Path,
    /// The per-worktree git dir (`HEAD`, index, `index.lock`, scry state). May
    /// live outside `repo_root` in a linked worktree, so it cannot be derived as
    /// `repo_root/.git`. Used by the lock gate to probe `index.lock`.
    git_dir: PathBuf,
    watching: bool,
    highlight_cache: RefCell<HighlightCache>,
    app: AppState,
}

/// What `apply_effect` tells the run loop to do after carrying out a keypress
/// effect. Side effects (clipboard, editor, store writes, overlay opening) are
/// handled inside `apply_effect`; only loop-control signals come back here, so
/// `run` stays pure scheduling.
enum EffectOutcome {
    /// Effect handled; continue the loop normally.
    Continue,
    /// Quit was requested; break the loop.
    Quit,
    /// A full refresh was requested; dispatch it to the rebuild worker.
    Refresh,
    /// A commit-overlay pick was made; dispatch its rebuild to the worker,
    /// carrying the new comparison and whether it narrows to a single commit.
    /// Boxed: `RebuildJob` is large (it owns a `ResolvedComparison`).
    Rescope(Box<RebuildJob>),
}

/// Spinner glyphs cycled in the footer while a rebuild is in flight. Braille
/// dots animate smoothly in any monospace TTY font.
const SPINNER_FRAMES: &[&str] = &[
    "\u{280B}", "\u{2819}", "\u{2839}", "\u{2838}", "\u{283C}", "\u{2834}", "\u{2826}", "\u{2827}",
    "\u{2807}", "\u{280F}",
];
/// Poll timeout while a rebuild is pending: short enough to animate the spinner
/// and notice the worker result promptly, without busy-spinning.
const REBUILD_POLL_INTERVAL_MS: u64 = 80;

/// Why a rebuild was requested. The trigger decides how the worker result is
/// applied on the UI thread (refresh re-anchors in place; the scope variants
/// adopt a new comparison and reload the scope-keyed stores).
#[derive(Clone)]
enum RebuildTrigger {
    /// `R` keypress or the filesystem watcher: rebuild the current scope.
    /// `force` re-applies even when content hashes match; `watch` first
    /// re-resolves the comparison on the worker (refs may have moved).
    Refresh { force: bool, watch: bool },
    /// A commit (or the original-comparison entry) was picked in the overlay.
    /// On success the UI thread pushes scope history and adopts the comparison.
    PickCommit { scoped: bool, allow_empty: bool },
    /// Backspace/`-`: pop scope history. `restore` is the entry to put back if
    /// the rebuild fails, so a transient error isn't destructive.
    ScopeBack {
        scoped: bool,
        restore: (ResolvedComparison, bool),
    },
}

/// A rebuild dispatched to the worker. `comparison` is the target to diff
/// against; for a watch refresh the worker may re-resolve and replace it.
#[derive(Clone)]
struct RebuildJob {
    comparison: ResolvedComparison,
    trigger: RebuildTrigger,
}

/// A request sent over the channel to the worker thread.
struct RebuildRequest {
    /// Monotonic id: the UI thread ignores results whose seq doesn't match the
    /// in-flight request (a superseded rebuild's late result is dropped).
    seq: u64,
    job: RebuildJob,
}

/// The worker's reply: the rebuilt file views (or an error), plus the resolved
/// comparison actually built against (a watch refresh may have re-resolved it).
struct RebuildResponse {
    seq: u64,
    job: RebuildJob,
    /// `Some` when a watch refresh re-resolved to a moved comparison; the UI
    /// thread adopts it and reloads the scope-keyed stores. `None` otherwise.
    resolved: Option<ResolvedComparison>,
    result: Result<Vec<DiffFileView>>,
}

/// In-flight rebuild tracked by the UI thread while the worker runs.
struct PendingRebuild {
    seq: u64,
    /// Spinner frame index, advanced each poll while pending.
    spinner_frame: usize,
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

/// The *meaning* of a single filesystem change, derived purely from its path.
///
/// macOS FSEvents coalesces a `git commit`'s near-simultaneous writes
/// (`index.lock` create→delete, `HEAD`, `refs/heads/<branch>`, `logs/HEAD`,
/// `COMMIT_EDITMSG`) into one batched event carrying several paths, so a single
/// boolean "is this relevant" cannot tell "a commit landed" from "a commit is
/// mid-flight". Classifying each path by meaning lets the event loop both decide
/// *whether* to rebuild and *when* it is safe to (see [`WatchSignal`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WatchChange {
    /// A ref moved (`HEAD`, `refs/heads/*`, `logs/`, `packed-refs`) or a
    /// working-tree file changed — the diff should be rebuilt.
    Rebuild,
    /// `.git/index.lock` appeared or was modified — a git operation (commit,
    /// stage) is in progress. Not noise: it gates *when* a rebuild may fire.
    LockActivity,
    /// scry's own state (`.git/scry/**`) or object/index churn we do not watch
    /// (`.git/objects/**`, `.git/index`) — never triggers a rebuild on its own.
    Ignored,
}

/// `.git/index.lock` — git's commit/stage in-progress sentinel.
const INDEX_LOCK_NAME: &str = "index.lock";

/// The git directories scry watches and probes. In a normal repo `git_dir` and
/// `common_dir` are the same `.git`; in a linked worktree they differ — `git_dir`
/// is the per-worktree dir (`HEAD`, index, `index.lock`, scry state) and
/// `common_dir` is the main `.git` (shared branch refs, `packed-refs`, reflogs).
/// Both live *outside* the worktree's working tree, so the watcher must add them
/// explicitly; classification must treat paths under *either* as git-internal.
#[derive(Clone, Debug)]
struct GitDirs {
    git_dir: PathBuf,
    common_dir: PathBuf,
}

impl GitDirs {
    fn resolve(repo_root: &Path) -> Result<Self> {
        Ok(Self {
            git_dir: get_git_dir(repo_root)?,
            common_dir: get_git_common_dir(repo_root)?,
        })
    }

    /// Whether `path` lies inside any git directory.
    fn contains(&self, path: &Path) -> bool {
        path.starts_with(&self.git_dir) || path.starts_with(&self.common_dir)
    }

    /// Whether `path` is in any `refs`/`logs` tree (a ref move).
    fn in_refs_or_logs(&self, path: &Path) -> bool {
        [&self.git_dir, &self.common_dir]
            .into_iter()
            .any(|dir| path.starts_with(dir.join("refs")) || path.starts_with(dir.join("logs")))
    }

    /// Whether `path` is scry's own state or git object/index churn — never a
    /// reason to rebuild. (Note: a worktree's `git_dir` nests under `common_dir`,
    /// so a `common_dir/objects` check also covers it.)
    fn is_internal_churn(&self, path: &Path) -> bool {
        path.starts_with(self.git_dir.join("scry"))
            || path.starts_with(self.git_dir.join("objects"))
            || path.starts_with(self.common_dir.join("objects"))
    }
}

/// Classify a single filesystem change at `path` by what it *means* for the
/// diff, relative to the repository's [`GitDirs`].
///
/// Working-tree edits and ref moves are [`WatchChange::Rebuild`]; the index lock
/// is [`WatchChange::LockActivity`]; scry's own writes and object/index churn are
/// [`WatchChange::Ignored`]. Pure function of the paths — unit-tested with
/// constructed absolute paths.
fn classify_change(path: &Path, git_dirs: &GitDirs) -> WatchChange {
    if !git_dirs.contains(path) {
        return WatchChange::Rebuild; // a working-tree file changed
    }
    // Inside a git dir from here on.
    let name = path.file_name().and_then(|name| name.to_str());
    if name == Some(INDEX_LOCK_NAME) {
        return WatchChange::LockActivity;
    }
    if git_dirs.is_internal_churn(path) || name == Some("index") {
        return WatchChange::Ignored;
    }
    if git_dirs.in_refs_or_logs(path) || matches!(name, Some("HEAD" | "packed-refs")) {
        return WatchChange::Rebuild;
    }
    // Anything else inside .git (e.g. COMMIT_EDITMSG, MERGE_MSG) is incidental
    // commit scaffolding — ignore it; the ref move in the same batch is what
    // actually signals the rebuild.
    WatchChange::Ignored
}

/// The net meaning of a *batch* of coalesced filesystem changes, folded from the
/// per-path [`WatchChange`] classifications. macOS delivers a commit as one event
/// with many paths; the loop needs the aggregate, not each path.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Default)]
struct WatchSignal {
    /// At least one path warrants rebuilding the diff (a ref moved or a
    /// working-tree file changed).
    rebuild: bool,
    /// At least one path was `.git/index.lock` activity — a git operation is (or
    /// just was) in progress, so a rebuild should wait for the lock to clear.
    lock_activity: bool,
}

impl WatchSignal {
    /// Fold one classified path into the running signal.
    fn fold(mut self, change: WatchChange) -> Self {
        match change {
            WatchChange::Rebuild => self.rebuild = true,
            WatchChange::LockActivity => self.lock_activity = true,
            WatchChange::Ignored => {}
        }
        self
    }

    /// Whether this batch carried anything the loop must act on.
    fn is_actionable(self) -> bool {
        self.rebuild || self.lock_activity
    }

    /// Classify every path in one filesystem event and fold them into a signal.
    fn from_paths<'p>(paths: impl IntoIterator<Item = &'p Path>, git_dirs: &GitDirs) -> Self {
        paths.into_iter().fold(WatchSignal::default(), |signal, p| {
            signal.fold(classify_change(p, git_dirs))
        })
    }
}

/// Whether the resolved base/head commits differ between two comparisons — i.e.
/// refs moved (branch switch, new commit, reset) and the diff must be rebuilt
/// against the fresh range rather than the one resolved at startup.
fn refs_moved(current: &ResolvedComparison, fresh: &ResolvedComparison) -> bool {
    current.base_commit != fresh.base_commit || current.head_commit != fresh.head_commit
}

/// What the lock gate says to do with a debounce-ready watch rebuild.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LockGate {
    /// No (or stale) lock — dispatch the rebuild now.
    Fire,
    /// `.git/index.lock` is held and the defer timeout has not elapsed — hold the
    /// rebuild back; it will be re-evaluated on the next loop iteration.
    Defer,
}

/// Decide whether a debounce-ready rebuild may fire while a commit/stage may be
/// in progress, given whether `.git/index.lock` currently exists, how long the
/// rebuild has already been deferred for the lock (`None` if not yet deferred),
/// and the deferral timeout. Pure so the policy is unit-tested without touching
/// the filesystem or a real clock.
///
/// Rule: while the lock exists, defer — *unless* the rebuild has been deferred
/// for at least `timeout`, in which case the lock is treated as stale and the
/// rebuild fires anyway so a crashed git can never wedge the refresh permanently.
fn lock_gate(lock_exists: bool, deferred_for: Option<Duration>, timeout: Duration) -> LockGate {
    if !lock_exists {
        return LockGate::Fire;
    }
    match deferred_for {
        Some(elapsed) if elapsed >= timeout => LockGate::Fire,
        _ => LockGate::Defer,
    }
}

/// Whether `.git/index.lock` exists right now. A best-effort filesystem probe:
/// any error (permissions, race) is read as "absent" so the gate never wedges
/// the refresh on an unreadable path.
fn index_lock_exists(git_dir: &Path) -> bool {
    git_dir.join(INDEX_LOCK_NAME).exists()
}

/// The minimal set of directories to watch recursively: the working tree, plus
/// any git dir not already covered by it. In a normal repo `.git` is under the
/// working tree, so this is just `[root]`. In a linked worktree the git dirs live
/// under the main repo (outside the working tree) and are added explicitly; a
/// worktree's `git_dir` nests under `common_dir`, so watching `common_dir`
/// recursively already covers it and it is deduped out.
fn watch_roots(root: &Path, git_dirs: &GitDirs) -> Vec<PathBuf> {
    let mut roots = vec![root.to_path_buf()];
    // common_dir before git_dir so the (nested) git_dir is skipped when present.
    for dir in [&git_dirs.common_dir, &git_dirs.git_dir] {
        if !roots.iter().any(|covered| dir.starts_with(covered)) {
            roots.push(dir.clone());
        }
    }
    roots
}

fn start_change_watcher(
    root: &Path,
) -> Result<(notify::RecommendedWatcher, Receiver<WatchSignal>)> {
    let (sender, receiver) = mpsc::channel();
    let git_dirs = GitDirs::resolve(root)?;
    let classify_dirs = git_dirs.clone();
    let mut watcher = notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
        let Ok(event) = result else {
            return;
        };
        if matches!(event.kind, EventKind::Access(_)) {
            return;
        }
        // Fold the (possibly coalesced) batch into one signal so the loop sees
        // both "a ref moved" and "index.lock is active" from a single commit.
        let signal =
            WatchSignal::from_paths(event.paths.iter().map(PathBuf::as_path), &classify_dirs);
        if signal.is_actionable() {
            let _ = sender.send(signal);
        }
    })
    .context("failed to create filesystem watcher")?;
    for watch_root in watch_roots(root, &git_dirs) {
        watcher
            .watch(&watch_root, RecursiveMode::Recursive)
            .with_context(|| format!("failed to watch {} for changes", watch_root.display()))?;
    }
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
    /// Drive the event loop on a worker-backed rebuild model.
    ///
    /// Diff rebuilds (refresh / commit-pick / scope-back) run on a dedicated
    /// worker thread so the TUI never freezes while git churns: the UI thread
    /// dispatches a [`RebuildJob`] over a channel, shows a footer spinner, and
    /// keeps the *old* views fully scrollable/interactive until the worker
    /// replies. When the result arrives it is applied on the UI thread (state
    /// mutation stays here, deterministic), and terminal input that piled up
    /// during the rebuild is drained so a burst of stale keys isn't replayed
    /// onto the freshly-swapped state.
    ///
    /// Startup is intentionally *not* worker-backed: the initial file views are
    /// built in `lib.rs` before this loop, so there is no startup rebuild to
    /// offload — only the three runtime triggers go async.
    fn run(&mut self) -> Result<()> {
        // The worker borrows only the rebuild/re-resolve closures (both
        // `Send + Sync` for the session lifetime), never `self`. A scoped thread
        // lets it hold those `'a` references without making them `'static`.
        let rebuild = self.rebuild;
        let reresolve = self.reresolve;

        std::thread::scope(|scope| -> Result<()> {
            let (request_tx, request_rx) = mpsc::channel::<RebuildRequest>();
            let (response_tx, response_rx) = mpsc::channel::<RebuildResponse>();

            scope.spawn(move || {
                rebuild_worker(request_rx, &response_tx, rebuild, reresolve);
            });

            let result = self.event_loop(&request_tx, &response_rx);
            // Drop the request sender so the worker's recv loop ends and the
            // scoped thread joins cleanly when this closure returns.
            drop(request_tx);
            result
        })
    }

    /// The per-worktree git dir the lock gate probes for `index.lock`. Resolved
    /// once at startup (it may live outside `repo_root` in a linked worktree).
    fn repo_root_git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// The actual event loop, parameterized over the worker channels.
    fn event_loop(
        &mut self,
        request_tx: &mpsc::Sender<RebuildRequest>,
        response_rx: &Receiver<RebuildResponse>,
    ) -> Result<()> {
        self.draw()?;

        let mut pending_change_at: Option<Instant> = None;
        // When a debounce-ready watch rebuild was first held back because
        // `.git/index.lock` exists (a commit/stage in progress). Used to bound
        // the deferral so a stale lock can't wedge the refresh forever.
        let mut lock_deferred_since: Option<Instant> = None;
        // Exponential backoff window for watch rebuilds: starts at the base,
        // doubles (capped) after each failed rebuild, resets to base on success.
        let mut debounce_ms = WATCH_DEBOUNCE_BASE_MS;
        // The in-flight rebuild, if any. While `Some`, new rebuild triggers are
        // suppressed (the worker handles one at a time) and the spinner runs.
        let mut pending: Option<PendingRebuild> = None;
        // Monotonic request id so a superseded rebuild's late result is ignored.
        let mut next_seq: u64 = 0;

        loop {
            let mut needs_redraw = false;
            // Triggered rebuild jobs collected this iteration; dispatched after
            // input handling so a single iteration can produce at most one.
            let mut requested_job: Option<RebuildJob> = None;

            // Poll faster while a rebuild is pending so the spinner animates and
            // the worker result is picked up promptly.
            let poll_ms = if pending.is_some() {
                REBUILD_POLL_INTERVAL_MS
            } else {
                EVENT_POLL_INTERVAL_MS
            };

            if event::poll(Duration::from_millis(poll_ms))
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
                        match self.apply_effect(effect)? {
                            EffectOutcome::Continue => {}
                            EffectOutcome::Quit => break,
                            EffectOutcome::Refresh => {
                                requested_job = Some(RebuildJob {
                                    comparison: self.current_comparison.clone(),
                                    trigger: RebuildTrigger::Refresh {
                                        force: true,
                                        watch: false,
                                    },
                                });
                            }
                            EffectOutcome::Rescope(job) => requested_job = Some(*job),
                        }
                    }
                    Event::Mouse(mouse) => {
                        let (columns, rows) =
                            crossterm::terminal::size().context("failed to read terminal size")?;
                        // A click on a commit row in the overlay picks it (or
                        // completes a range when an anchor is marked).
                        match handle_mouse(mouse, &self.files, &mut self.app, columns, rows) {
                            Effect::PickCommit(picked) => {
                                requested_job = self.prepare_commit_pick(picked);
                            }
                            Effect::PickCommitRange(anchor, endpoint) => {
                                requested_job = self.prepare_commit_range_pick(anchor, endpoint);
                            }
                            _ => {}
                        }
                        needs_redraw = true;
                    }
                    Event::Resize(_, rows) => {
                        // Preserve *what the user is looking at* across the
                        // resize, not the raw row index: re-anchor the scroll
                        // offset to the same content line against the new
                        // viewport height. Without this, growing the terminal
                        // clamps the offset up and the top line drifts away
                        // permanently. `rows` is the new terminal height.
                        self.app.anchor_scroll_across_resize(&self.files, rows);
                        needs_redraw = true;
                    }
                    Event::FocusGained | Event::FocusLost | Event::Paste(_) => {}
                }
            }

            if let Some(receiver) = self.change_receiver {
                // Fold every coalesced batch drained this iteration into one
                // signal: a commit may arrive as several events (the lock create,
                // the ref moves, the lock delete), and we want their aggregate.
                let mut batch = WatchSignal::default();
                while let Ok(signal) = receiver.try_recv() {
                    batch.rebuild |= signal.rebuild;
                    batch.lock_activity |= signal.lock_activity;
                }
                if batch.is_actionable() {
                    // Arm (or re-arm) the debounce. Even a pure lock signal arms
                    // it: the ref move that ends the commit may land in a later
                    // batch, and the debounce + lock gate below hold the rebuild
                    // until the lock clears, then fire it once for the settled
                    // commit.
                    pending_change_at = Some(Instant::now());
                    // New lock activity restarts the deferral clock so an
                    // in-progress commit isn't mistaken for a stale lock.
                    if batch.lock_activity {
                        lock_deferred_since = None;
                    }
                    // Fresh filesystem activity: drop any backoff accrued from a
                    // transient mid-commit failure (git's `index.lock`/ref-lock
                    // churn makes the first rebuild error and double the window).
                    // Without this, a commit's settled refresh keeps using the
                    // grown debounce and lags seconds behind. The backoff still
                    // protects a genuinely-stuck rebuild that retries with no new
                    // events.
                    debounce_ms = WATCH_DEBOUNCE_BASE_MS;
                }
            }

            // A debounced watch change arms a refresh job — but only when no
            // rebuild is already in flight (the worker handles one at a time;
            // the change stays armed and fires once the current one lands).
            if pending.is_none()
                && requested_job.is_none()
                && let Some(changed_at) = pending_change_at
                && changed_at.elapsed() >= Duration::from_millis(debounce_ms)
            {
                // index.lock gate: if a commit/stage is mid-flight, hold the
                // rebuild back until the lock clears so we never diff a
                // half-written index. A lock still held past the defer timeout is
                // treated as stale and the rebuild fires anyway.
                let lock_exists = index_lock_exists(self.repo_root_git_dir());
                let deferred_for = lock_deferred_since.map(|since| since.elapsed());
                let gate = lock_gate(
                    lock_exists,
                    deferred_for,
                    Duration::from_millis(INDEX_LOCK_DEFER_TIMEOUT_MS),
                );
                match gate {
                    LockGate::Defer => {
                        // Leave `pending_change_at` armed and remember when the
                        // deferral began; re-evaluated next iteration once the
                        // lock is gone. Faster polling keeps the wait responsive.
                        if lock_deferred_since.is_none() {
                            lock_deferred_since = Some(Instant::now());
                        }
                    }
                    LockGate::Fire => {
                        pending_change_at = None;
                        lock_deferred_since = None;
                        // A historical commit cannot change on disk: watch-triggered
                        // rebuilds are dropped while scoped (manual refresh still works).
                        if !self.commit_scoped {
                            requested_job = Some(RebuildJob {
                                comparison: self.current_comparison.clone(),
                                trigger: RebuildTrigger::Refresh {
                                    force: false,
                                    watch: true,
                                },
                            });
                        }
                    }
                }
            }

            // Dispatch a newly-requested rebuild to the worker — unless one is
            // already in flight, in which case it is dropped (R is idempotent;
            // a scope change while rebuilding is rare and the user can retry).
            if let Some(job) = requested_job {
                if pending.is_some() {
                    self.app.notice = Some("rebuild already in progress…".to_string());
                    needs_redraw = true;
                } else {
                    next_seq += 1;
                    let seq = next_seq;
                    // Send may fail only if the worker died; treat as fatal.
                    request_tx
                        .send(RebuildRequest { seq, job })
                        .context("rebuild worker is gone")?;
                    pending = Some(PendingRebuild {
                        seq,
                        spinner_frame: 0,
                    });
                    needs_redraw = true;
                }
            }

            // Advance the spinner and pick up the worker result, if any.
            if let Some(state) = pending.as_mut() {
                state.spinner_frame = state.spinner_frame.wrapping_add(1);
                let frame = SPINNER_FRAMES[state.spinner_frame % SPINNER_FRAMES.len()];
                self.app.notice = Some(format!("{frame} rebuilding…"));
                needs_redraw = true;

                // Drain to the freshest response for this seq; ignore stale ones
                // from a superseded request (defensive — only one is in flight).
                let mut latest: Option<RebuildResponse> = None;
                while let Ok(response) = response_rx.try_recv() {
                    if response.seq == state.seq {
                        latest = Some(response);
                    }
                }
                if let Some(response) = latest {
                    pending = None;
                    self.app.notice = None;
                    // Only a scope change (commit pick / scope-back) swaps the
                    // whole view context, where keys typed against the old scope
                    // could misapply to a different file set. A watch or manual
                    // refresh keeps the same comparison, so queued input stays
                    // valid — dropping it would eat deliberate keystrokes (e.g.
                    // the `b`/Space pressed on first load while an initial watch
                    // rebuild was in flight, making the commit overlay feel dead).
                    let scope_change = matches!(
                        response.job.trigger,
                        RebuildTrigger::PickCommit { .. } | RebuildTrigger::ScopeBack { .. }
                    );
                    let outcome = self.apply_rebuild_response(response, &mut debounce_ms);
                    if outcome.applied && scope_change {
                        self.drain_pending_input()?;
                    }
                    // A failed watch refresh re-arms the debounce to retry.
                    if outcome.rearm_watch {
                        pending_change_at = Some(Instant::now());
                    }
                    needs_redraw = true;
                }
            }

            if needs_redraw {
                self.draw()?;
            }
        }

        Ok(())
    }

    /// Discard terminal input events already queued (non-blocking) so a burst of
    /// keys typed against the old views during a rebuild isn't replayed onto the
    /// just-swapped state. Resize events are kept (a pending resize must still
    /// reflow) by triggering a redraw via the caller's normal path on the next
    /// iteration; here we simply drop everything queued right now.
    fn drain_pending_input(&self) -> Result<()> {
        while event::poll(Duration::from_millis(0)).context("failed to poll terminal events")? {
            // Reading clears the event from the queue; the value is discarded.
            let _ = event::read().context("failed to read terminal event")?;
        }
        Ok(())
    }

    /// Carry out a single keypress [`Effect`]: clipboard/editor side effects,
    /// store writes, overlay management, and scope changes all happen here. The
    /// returned [`EffectOutcome`] hands the loop only the control signals it
    /// needs (quit / refresh), keeping `run` a pure scheduler. This is the seam
    /// a later worker-thread rebuild (D10) hooks into.
    fn apply_effect(&mut self, effect: Effect) -> Result<EffectOutcome> {
        match effect {
            Effect::None => {}
            Effect::Quit => {
                self.save_session();
                return Ok(EffectOutcome::Quit);
            }
            Effect::Refresh => return Ok(EffectOutcome::Refresh),
            Effect::ReviewToggled(file_index, reviewed) => {
                self.review_store.set_reviewed(
                    &self.files[file_index].review_key,
                    self.files[file_index].descriptor.identity_path(),
                    reviewed,
                );
                self.review_store.persist()?;
                let flags = self.review_store.changed_since_review_flags(&self.files);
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
                // copy_to_clipboard echoes the copied text in its notice (fine
                // for a path); a multi-line diff would be unreadable, so report
                // by label + line count.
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
                    format!("exported {} note(s): {}", self.note_store.count(), copied)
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
                    Ok(items) if !items.is_empty() => self.app.open_commit_overlay(items),
                    Ok(_) => {
                        self.app.notice = Some("no commits in comparison range".to_string());
                    }
                    Err(error) => {
                        let notice = format!("commit list failed: {error:#}");
                        self.app.push_log(notice.clone());
                        self.app.notice = Some(notice);
                    }
                }
            }
            Effect::PickCommit(picked) => {
                if let Some(job) = self.prepare_commit_pick(picked) {
                    return Ok(EffectOutcome::Rescope(Box::new(job)));
                }
            }
            Effect::PickCommitRange(anchor, endpoint) => {
                if let Some(job) = self.prepare_commit_range_pick(anchor, endpoint) {
                    return Ok(EffectOutcome::Rescope(Box::new(job)));
                }
            }
            Effect::ScopeBack => {
                if let Some(job) = self.prepare_scope_back() {
                    return Ok(EffectOutcome::Rescope(Box::new(job)));
                }
            }
        }
        Ok(EffectOutcome::Continue)
    }

    /// Resolve a commit-overlay pick into a [`RebuildJob`] for the worker. The
    /// git resolution (`resolve_commit_comparison`) is cheap (a rev-parse) and
    /// stays on the UI thread; the expensive diff build is what the worker does.
    /// Returns `None` (logging a notice) when resolution fails — no job is
    /// dispatched. State mutation (scope history, `current_comparison`) is
    /// deferred to [`apply_rebuild_response`] once the rebuild succeeds.
    fn prepare_commit_pick(&mut self, picked: CommitListItem) -> Option<RebuildJob> {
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
                return None;
            }
        };
        // Restoring the original may land on a clean tree (the empty state
        // handles it); scoping into a commit still refuses an empty diff.
        let allow_empty = !scoped;
        Some(RebuildJob {
            comparison: new_comparison,
            trigger: RebuildTrigger::PickCommit {
                scoped,
                allow_empty,
            },
        })
    }

    /// Resolve an overlay range pick (anchor + endpoint, both commits) into a
    /// [`RebuildJob`] for the worker. Both ends are `CommitListItem::Commit`
    /// (the overlay only emits a range for two commits); `Original` never
    /// reaches here. Order is handled in `resolve_commit_range_comparison`
    /// (`older^..newer`). A failed resolution logs a notice and dispatches no
    /// job, matching the single-commit path. The resulting scope is one entry
    /// in the scope history, so scope-back pops the whole range at once.
    fn prepare_commit_range_pick(
        &mut self,
        anchor: CommitListItem,
        endpoint: CommitListItem,
    ) -> Option<RebuildJob> {
        let (CommitListItem::Commit(a), CommitListItem::Commit(b)) = (&anchor, &endpoint) else {
            // Defensive: a non-commit bound can't form a range. Fall back to
            // scoping the endpoint alone rather than dropping the action.
            return self.prepare_commit_pick(endpoint);
        };
        let new_comparison = match resolve_commit_range_comparison(self.repo_root, a, b) {
            Ok(comparison) => comparison,
            Err(error) => {
                let notice = format!("range scope failed: {error:#}");
                self.app.push_log(notice.clone());
                self.app.notice = Some(notice);
                return None;
            }
        };
        Some(RebuildJob {
            comparison: new_comparison,
            trigger: RebuildTrigger::PickCommit {
                scoped: true,
                allow_empty: false,
            },
        })
    }

    /// Pop the scope history and return a [`RebuildJob`] for the previous
    /// comparison (browser-back semantics for `b` commit scoping). The popped
    /// entry is carried in the trigger so [`apply_rebuild_response`] can put it
    /// back if the rebuild fails. Returns `None` when the history is empty.
    fn prepare_scope_back(&mut self) -> Option<RebuildJob> {
        let Some((previous, scoped)) = self.scope_history.pop() else {
            self.app.notice = Some("no previous scope".to_string());
            return None;
        };
        Some(RebuildJob {
            comparison: previous.clone(),
            trigger: RebuildTrigger::ScopeBack {
                scoped,
                restore: (previous, scoped),
            },
        })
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
            .save(current_file, self.app.scroll_offset.get());
    }

    /// Carry worker-built `new_files` into the current scope, preserving the
    /// previous position. Returns false when the rebuilt views are identical to
    /// the current ones (review keys hash file content), so callers can skip the
    /// redraw. `force` (manual `R`) applies even when hashes match.
    fn apply_refresh(&mut self, new_files: Vec<DiffFileView>, force: bool) -> bool {
        // force: a manual refresh (R) rebuilds even when review keys (content
        // hashes) match, so the user always gets a fresh diff on demand.
        let unchanged = !force
            && new_files.len() == self.files.len()
            && new_files
                .iter()
                .zip(self.files.iter())
                .all(|(new, old)| new.review_key == old.review_key);
        if unchanged {
            return false;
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
        true
    }

    /// Re-scope the review to `new_comparison` using worker-built `new_files`:
    /// reload the comparison-keyed review and note stores and reset app state
    /// (preserving view prefs via `AppState::rebuilt`). Unless `allow_empty`,
    /// returns false — leaving everything untouched — when the new scope has no
    /// changed files, so scoping *into* an empty commit is refused; going back
    /// or restoring passes `allow_empty` because the empty state (banner +
    /// recent-commit picker) handles a clean tree gracefully.
    fn apply_scope(
        &mut self,
        new_comparison: &ResolvedComparison,
        new_files: Vec<DiffFileView>,
        allow_empty: bool,
    ) -> Result<bool> {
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

    /// Apply a worker [`RebuildResponse`] on the UI thread (all state mutation
    /// stays here, deterministic). Dispatches on the trigger that produced it:
    /// a refresh re-anchors in place; the scope variants adopt a new comparison
    /// and reload the scope-keyed stores. Errors keep the current view and are
    /// surfaced to the footer; a watch refresh re-arms the debounce to retry.
    fn apply_rebuild_response(
        &mut self,
        response: RebuildResponse,
        debounce_ms: &mut u64,
    ) -> RebuildOutcome {
        let RebuildResponse {
            job,
            resolved,
            result,
            ..
        } = response;

        let new_files = match result {
            Ok(files) => files,
            Err(error) => {
                // Transient failures (e.g. git index.lock mid-commit) keep the
                // current view. Surface to the footer notice (not just the log).
                let notice = format!("rebuild failed (retrying): {error:#}");
                self.app.push_log(notice.clone());
                self.app.notice = Some(notice);
                let rearm = matches!(job.trigger, RebuildTrigger::Refresh { watch: true, .. });
                if rearm {
                    *debounce_ms = (*debounce_ms * 2).min(WATCH_DEBOUNCE_MAX_MS);
                }
                return RebuildOutcome {
                    applied: false,
                    rearm_watch: rearm,
                };
            }
        };

        match job.trigger.clone() {
            RebuildTrigger::Refresh { force, watch: _ } => {
                // A watch refresh that re-resolved adopts the fresh comparison
                // and reloads the scope-keyed stores (best-effort) before the
                // file swap — including clearing to an empty diff once every
                // change is committed in an `--only-uncommitted` view.
                if let Some(fresh) = resolved {
                    if let Ok(store) = ReviewStore::load(self.repo_root, &fresh) {
                        self.review_store = store;
                    }
                    if let Ok(store) = NoteStore::load(self.repo_root, &fresh) {
                        self.note_store = store;
                    }
                    self.session_store = SessionStore::load(self.repo_root, &fresh);
                    self.app
                        .push_log(format!("refs moved — re-resolved: {}", fresh.summary));
                    self.current_comparison = fresh;
                    // Keep the commit-browser baseline tracking HEAD. While
                    // unscoped, `original` == `current`; if it doesn't follow a
                    // re-resolve, the `b` overlay keeps listing the startup
                    // HEAD's history (stale after any new commit). When the user
                    // has drilled into a commit scope, leave `original` as the
                    // pre-scope baseline that backspace/- returns to.
                    if !self.commit_scoped {
                        self.original_comparison = self.current_comparison.clone();
                    }
                }
                // A re-resolve forces a re-anchor (the file set changed out from
                // under us), matching the old refs-moved behavior.
                let force_apply = force || resolved_force(&job);
                if self.apply_refresh(new_files, force_apply) {
                    // Files are index-keyed in the cache; a rebuild can reshuffle
                    // every index — drop the cache.
                    self.highlight_cache.borrow_mut().invalidate();
                    let count = self.files.len();
                    self.app
                        .push_log(format!("refreshed: {count} file(s) in diff"));
                }
                *debounce_ms = WATCH_DEBOUNCE_BASE_MS;
                RebuildOutcome {
                    applied: true,
                    rearm_watch: false,
                }
            }
            RebuildTrigger::PickCommit {
                scoped,
                allow_empty,
            } => {
                match self.apply_scope(&job.comparison, new_files, allow_empty) {
                    Ok(true) => {
                        // Remember where we were so backspace/- can return to it.
                        self.scope_history
                            .push((self.current_comparison.clone(), self.commit_scoped));
                        self.commit_scoped = scoped;
                        self.current_comparison = job.comparison.clone();
                        // New file set: index-keyed styled ranges are stale.
                        self.highlight_cache.borrow_mut().invalidate();
                        self.app
                            .push_log(format!("scope: {}", self.current_comparison.summary));
                    }
                    Ok(false) => {
                        self.app.notice =
                            Some(format!("no changed files in {}", job.comparison.summary));
                    }
                    Err(error) => {
                        let notice = format!("scope switch failed: {error:#}");
                        self.app.push_log(notice.clone());
                        self.app.notice = Some(notice);
                    }
                }
                RebuildOutcome {
                    applied: true,
                    rearm_watch: false,
                }
            }
            RebuildTrigger::ScopeBack { scoped, restore } => {
                match self.apply_scope(&job.comparison, new_files, true) {
                    Ok(_) => {
                        self.commit_scoped = scoped;
                        self.current_comparison = job.comparison.clone();
                        self.highlight_cache.borrow_mut().invalidate();
                        self.app.push_log(format!(
                            "scope: back to {}",
                            self.current_comparison.summary
                        ));
                    }
                    Err(error) => {
                        // Restore the popped entry so a transient failure isn't
                        // destructive (the user can retry backspace/-).
                        self.scope_history.push(restore);
                        let notice = format!("scope back failed: {error:#}");
                        self.app.push_log(notice.clone());
                        self.app.notice = Some(notice);
                    }
                }
                RebuildOutcome {
                    applied: true,
                    rearm_watch: false,
                }
            }
        }
    }
}

/// Whether a refresh response carried a re-resolved comparison — which means
/// the file set changed out from under us and `apply_refresh` must re-anchor
/// even if content hashes happen to match.
fn resolved_force(job: &RebuildJob) -> bool {
    matches!(job.trigger, RebuildTrigger::Refresh { watch: true, .. })
}

/// What [`apply_rebuild_response`](ReviewSession::apply_rebuild_response) tells
/// the loop after applying a worker result.
struct RebuildOutcome {
    /// True when new state was swapped in (or attempted) — the loop then drains
    /// stale queued input. False on a failed rebuild that kept the old view.
    applied: bool,
    /// True when a watch refresh failed and the debounce should be re-armed.
    rearm_watch: bool,
}

/// The worker thread: receive [`RebuildRequest`]s, run the (git-touching) diff
/// rebuild off the UI thread, and send a [`RebuildResponse`] back. A watch
/// refresh re-resolves the comparison first (refs may have moved) and rebuilds
/// against the fresh range, returning it so the UI thread can adopt it. The loop
/// ends when the request channel closes (the UI thread drops its sender on exit).
fn rebuild_worker(
    request_rx: Receiver<RebuildRequest>,
    response_tx: &mpsc::Sender<RebuildResponse>,
    rebuild: &RebuildFileViews<'_>,
    reresolve: &ReresolveComparison<'_>,
) {
    while let Ok(RebuildRequest { seq, mut job }) = request_rx.recv() {
        let mut resolved: Option<ResolvedComparison> = None;

        // A watch refresh re-resolves first: a branch switch, a new commit, or a
        // reset moves the refs, and rebuilding against the stale range would
        // silently diff the wrong thing. Only adopt the fresh comparison when
        // the refs actually moved (otherwise the in-place refresh suffices).
        if let RebuildTrigger::Refresh { watch: true, .. } = job.trigger
            && let Ok(fresh) = reresolve()
            && refs_moved(&job.comparison, &fresh)
        {
            job.comparison = fresh.clone();
            resolved = Some(fresh);
        }

        let result = rebuild(&job.comparison);
        let response = RebuildResponse {
            seq,
            job,
            resolved,
            result,
        };
        if response_tx.send(response).is_err() {
            // UI thread is gone (session ended) — stop the worker.
            break;
        }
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
        app.scroll_offset = DisplayRow::new(state.scroll_offset);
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
    // so the panic message is preserved — and `main` installed the
    // crash-report hook as that previous hook, so the crash file is written
    // (and its path printed to the now-restored stderr) after teardown.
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
            git_dir: get_git_dir(repo_root).unwrap_or_else(|_| repo_root.join(".git")),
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
    use super::{
        GitDirs, LockGate, WatchChange, WatchSignal, classify_change, lock_gate, refs_moved,
        watch_roots,
    };
    use crate::model::{ResolvedComparison, StrategyId};
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    fn git_dir() -> GitDirs {
        // Normal repo: per-worktree and common dir are the same `.git`.
        GitDirs {
            git_dir: PathBuf::from("/repo/.git"),
            common_dir: PathBuf::from("/repo/.git"),
        }
    }

    /// Linked worktree: per-worktree dir under the main repo's `worktrees/`,
    /// shared refs in the main `.git` (which is `git_dir`'s ancestor).
    fn worktree_dirs() -> GitDirs {
        GitDirs {
            git_dir: PathBuf::from("/main/.git/worktrees/wt"),
            common_dir: PathBuf::from("/main/.git"),
        }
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

    fn classify(path: &str) -> WatchChange {
        classify_change(Path::new(path), &git_dir())
    }

    #[test]
    fn classify_working_tree_and_ref_moves_as_rebuild() {
        // A working-tree edit and every ref-moving path are "rebuild" signals.
        assert_eq!(classify("/repo/src/main.rs"), WatchChange::Rebuild);
        assert_eq!(classify("/repo/.git/refs/heads/x"), WatchChange::Rebuild);
        assert_eq!(classify("/repo/.git/logs/HEAD"), WatchChange::Rebuild);
        assert_eq!(classify("/repo/.git/HEAD"), WatchChange::Rebuild);
        assert_eq!(classify("/repo/.git/packed-refs"), WatchChange::Rebuild);
    }

    #[test]
    fn classify_index_lock_as_lock_activity() {
        // index.lock is the "git operation in progress" signal — not noise.
        assert_eq!(classify("/repo/.git/index.lock"), WatchChange::LockActivity);
    }

    #[test]
    fn classify_scry_state_and_object_index_churn_as_ignored() {
        assert_eq!(classify("/repo/.git/scry/reviewed/y"), WatchChange::Ignored);
        assert_eq!(classify("/repo/.git/index"), WatchChange::Ignored);
        assert_eq!(classify("/repo/.git/objects/ab/cd"), WatchChange::Ignored);
        // Commit scaffolding files are incidental — the ref move in the same
        // batch is what actually triggers the rebuild.
        assert_eq!(classify("/repo/.git/COMMIT_EDITMSG"), WatchChange::Ignored);
        assert_eq!(classify("/repo/.git/MERGE_MSG"), WatchChange::Ignored);
    }

    #[test]
    fn classify_handles_linked_worktree_dirs() {
        let dirs = worktree_dirs();
        let c = |p: &str| classify_change(Path::new(p), &dirs);
        // Working-tree edit inside the worktree (outside both git dirs).
        assert_eq!(c("/worktree/src/main.rs"), WatchChange::Rebuild);
        // HEAD/index/lock live in the per-worktree dir.
        assert_eq!(c("/main/.git/worktrees/wt/HEAD"), WatchChange::Rebuild);
        assert_eq!(c("/main/.git/worktrees/wt/index"), WatchChange::Ignored);
        assert_eq!(
            c("/main/.git/worktrees/wt/index.lock"),
            WatchChange::LockActivity
        );
        // Per-worktree reflog is a ref move.
        assert_eq!(c("/main/.git/worktrees/wt/logs/HEAD"), WatchChange::Rebuild);
        // scry state lives under the per-worktree dir — never a rebuild.
        assert_eq!(
            c("/main/.git/worktrees/wt/scry/reviewed/y"),
            WatchChange::Ignored
        );
        // Shared branch refs / packed-refs live in the common dir.
        assert_eq!(c("/main/.git/refs/heads/main"), WatchChange::Rebuild);
        assert_eq!(c("/main/.git/packed-refs"), WatchChange::Rebuild);
        // Shared objects are churn, not a rebuild.
        assert_eq!(c("/main/.git/objects/ab/cd"), WatchChange::Ignored);
    }

    #[test]
    fn watch_roots_normal_repo_is_just_the_working_tree() {
        // `.git` nests under the working tree, so a single recursive watch covers
        // everything — no extra watches added.
        let roots = watch_roots(Path::new("/repo"), &git_dir());
        assert_eq!(roots, vec![PathBuf::from("/repo")]);
    }

    #[test]
    fn watch_roots_worktree_adds_only_the_common_dir() {
        // The per-worktree dir nests under the common dir, so watching the common
        // dir recursively covers it — only `[worktree, common]` is needed.
        let roots = watch_roots(Path::new("/worktree"), &worktree_dirs());
        assert_eq!(
            roots,
            vec![PathBuf::from("/worktree"), PathBuf::from("/main/.git")]
        );
    }

    #[test]
    fn watch_signal_folds_a_coalesced_commit_batch() {
        // A macOS-coalesced commit: index.lock create, HEAD + ref moves, log,
        // editmsg — all in one event. The fold must report BOTH that a rebuild
        // is warranted and that lock activity was seen (so the loop gates it).
        let git = git_dir();
        let paths = [
            PathBuf::from("/repo/.git/index.lock"),
            PathBuf::from("/repo/.git/HEAD"),
            PathBuf::from("/repo/.git/refs/heads/main"),
            PathBuf::from("/repo/.git/logs/HEAD"),
            PathBuf::from("/repo/.git/COMMIT_EDITMSG"),
        ];
        let signal = WatchSignal::from_paths(paths.iter().map(PathBuf::as_path), &git);
        assert!(signal.rebuild);
        assert!(signal.lock_activity);
        assert!(signal.is_actionable());
    }

    #[test]
    fn watch_signal_ignores_pure_noise_batch() {
        let git = git_dir();
        let paths = [
            PathBuf::from("/repo/.git/objects/ab/cd"),
            PathBuf::from("/repo/.git/scry/reviewed/y"),
            PathBuf::from("/repo/.git/index"),
        ];
        let signal = WatchSignal::from_paths(paths.iter().map(PathBuf::as_path), &git);
        assert!(!signal.is_actionable());
    }

    #[test]
    fn watch_signal_lock_only_batch_is_actionable_without_rebuild() {
        // A bare lock create (no ref move yet) is actionable so the loop arms the
        // debounce and waits for the lock to clear, but does not itself rebuild.
        let git = git_dir();
        let signal = WatchSignal::from_paths([Path::new("/repo/.git/index.lock")], &git);
        assert!(signal.lock_activity);
        assert!(!signal.rebuild);
        assert!(signal.is_actionable());
    }

    #[test]
    fn lock_gate_fires_when_no_lock() {
        let timeout = Duration::from_secs(10);
        assert_eq!(lock_gate(false, None, timeout), LockGate::Fire);
        // Even if a deferral clock is set, an absent lock fires immediately.
        assert_eq!(
            lock_gate(false, Some(Duration::from_secs(1)), timeout),
            LockGate::Fire
        );
    }

    #[test]
    fn lock_gate_defers_while_lock_held_within_timeout() {
        let timeout = Duration::from_secs(10);
        assert_eq!(lock_gate(true, None, timeout), LockGate::Defer);
        assert_eq!(
            lock_gate(true, Some(Duration::from_secs(3)), timeout),
            LockGate::Defer
        );
    }

    #[test]
    fn lock_gate_fires_when_lock_is_stale_past_timeout() {
        let timeout = Duration::from_secs(10);
        // A lock still held at/after the timeout is treated as stale.
        assert_eq!(
            lock_gate(true, Some(Duration::from_secs(10)), timeout),
            LockGate::Fire
        );
        assert_eq!(
            lock_gate(true, Some(Duration::from_secs(11)), timeout),
            LockGate::Fire
        );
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

    mod worker {
        use super::comparison;
        use crate::model::DiffFileView;
        use crate::terminal::{
            RebuildFileViews, RebuildJob, RebuildRequest, RebuildResponse, RebuildTrigger,
            ReresolveComparison, rebuild_worker,
        };
        use std::sync::Mutex;
        use std::sync::mpsc;

        /// Drive `rebuild_worker` for one request and return its response. The
        /// rebuild closure records the comparison it was handed so the test can
        /// assert which range was actually diffed.
        fn run_once(
            job: RebuildJob,
            reresolve: &ReresolveComparison<'_>,
        ) -> (RebuildResponse, Vec<String>) {
            let seen: Mutex<Vec<String>> = Mutex::new(Vec::new());
            let rebuild: Box<RebuildFileViews<'_>> = Box::new(|target| {
                seen.lock()
                    .unwrap()
                    .push(format!("{}..{}", target.base_commit, target.head_commit));
                Ok::<Vec<DiffFileView>, anyhow::Error>(Vec::new())
            });

            let (request_tx, request_rx) = mpsc::channel::<RebuildRequest>();
            let (response_tx, response_rx) = mpsc::channel::<RebuildResponse>();
            request_tx.send(RebuildRequest { seq: 7, job }).unwrap();
            // Drop the sender so the worker's recv loop ends after one request.
            drop(request_tx);
            rebuild_worker(request_rx, &response_tx, &*rebuild, reresolve);

            let response = response_rx.recv().expect("worker sent a response");
            // Drop the closure (which borrows `seen`) before taking `seen` out.
            drop(rebuild);
            let seen = seen.into_inner().unwrap();
            (response, seen)
        }

        #[test]
        fn non_watch_refresh_builds_against_given_comparison_without_reresolving() {
            let reresolve: Box<ReresolveComparison<'_>> =
                Box::new(|| panic!("non-watch refresh must not re-resolve"));
            let job = RebuildJob {
                comparison: comparison("aaa", "bbb"),
                trigger: RebuildTrigger::Refresh {
                    force: true,
                    watch: false,
                },
            };
            let (response, seen) = run_once(job, &*reresolve);
            assert_eq!(response.seq, 7);
            assert!(response.resolved.is_none());
            assert_eq!(seen, vec!["aaa..bbb".to_string()]);
        }

        #[test]
        fn watch_refresh_adopts_moved_comparison_and_builds_against_it() {
            // Re-resolve reports refs moved (head bbb -> ccc): the worker should
            // adopt the fresh comparison and diff against it.
            let reresolve: Box<ReresolveComparison<'_>> = Box::new(|| Ok(comparison("aaa", "ccc")));
            let job = RebuildJob {
                comparison: comparison("aaa", "bbb"),
                trigger: RebuildTrigger::Refresh {
                    force: false,
                    watch: true,
                },
            };
            let (response, seen) = run_once(job, &*reresolve);
            let resolved = response.resolved.expect("re-resolved comparison adopted");
            assert_eq!(resolved.head_commit, "ccc");
            assert_eq!(seen, vec!["aaa..ccc".to_string()]);
        }

        #[test]
        fn watch_refresh_keeps_comparison_when_refs_did_not_move() {
            // Re-resolve returns the same range: no adoption, build in place.
            let reresolve: Box<ReresolveComparison<'_>> = Box::new(|| Ok(comparison("aaa", "bbb")));
            let job = RebuildJob {
                comparison: comparison("aaa", "bbb"),
                trigger: RebuildTrigger::Refresh {
                    force: false,
                    watch: true,
                },
            };
            let (response, seen) = run_once(job, &*reresolve);
            assert!(response.resolved.is_none());
            assert_eq!(seen, vec!["aaa..bbb".to_string()]);
        }

        #[test]
        fn scope_pick_builds_against_target_without_reresolving() {
            let reresolve: Box<ReresolveComparison<'_>> =
                Box::new(|| panic!("scope pick must not re-resolve"));
            let job = RebuildJob {
                comparison: comparison("aaa", "ddd"),
                trigger: RebuildTrigger::PickCommit {
                    scoped: true,
                    allow_empty: false,
                },
            };
            let (response, seen) = run_once(job, &*reresolve);
            assert!(response.resolved.is_none());
            assert_eq!(seen, vec!["aaa..ddd".to_string()]);
        }
    }
}

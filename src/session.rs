//! Per-scope UI session state, persisted under `.git/scry/session/`.
//!
//! On reopen, scry restores the file you were last looking at and its scroll
//! offset, keyed by the same comparison-scope key the review/note stores use
//! (so each branch/range comparison remembers its own position). The format is
//! the same hand-rolled `key=value` text the sibling stores use rather than a
//! new serialization dependency.
//!
//! Persistence is strictly best-effort: a missing directory, an unreadable
//! file, or a malformed line never fails startup — [`SessionStore::load`]
//! returns an empty store and the app falls back to its default first-change
//! position.

use std::{fs, path::PathBuf};

use crate::{
    model::ResolvedComparison,
    review::{comparison_scope_key, get_git_dir},
};

const SESSION_DIRECTORY: &str = "scry/session";

/// The restorable UI position for one comparison scope.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SessionState {
    /// Display path of the file that was focused. `None` until first saved.
    pub(crate) current_file: Option<String>,
    /// Vertical scroll offset within that file.
    pub(crate) scroll_offset: usize,
}

/// Loads and saves [`SessionState`] for a single comparison scope. Holds the
/// resolved on-disk path so a save doesn't have to re-derive the git dir.
pub(crate) struct SessionStore {
    path: Option<PathBuf>,
    state: SessionState,
}

impl SessionStore {
    /// Load the saved session for `comparison`, falling back to an empty state
    /// on any failure (no git dir, missing file, unreadable, malformed). Never
    /// returns an error — session restore must not block startup.
    pub(crate) fn load(repo_root: &std::path::Path, comparison: &ResolvedComparison) -> Self {
        let path = Self::resolve_path(repo_root, comparison);
        let state = path
            .as_ref()
            .and_then(|path| fs::read_to_string(path).ok())
            .map(|raw| parse_session(&raw))
            .unwrap_or_default();
        Self { path, state }
    }

    fn resolve_path(
        repo_root: &std::path::Path,
        comparison: &ResolvedComparison,
    ) -> Option<PathBuf> {
        let git_dir = get_git_dir(repo_root).ok()?;
        let scope_key = comparison_scope_key(comparison);
        Some(
            git_dir
                .join(SESSION_DIRECTORY)
                .join(format!("{scope_key}.txt")),
        )
    }

    /// The restored state (empty when nothing was saved or load failed).
    pub(crate) fn state(&self) -> &SessionState {
        &self.state
    }

    /// Persist the given position for this scope. Best-effort: a write failure
    /// (or an unresolved path) is silently dropped so the caller never has to
    /// treat a session save as fatal.
    pub(crate) fn save(&mut self, current_file: Option<&str>, scroll_offset: usize) {
        self.state = SessionState {
            current_file: current_file.map(str::to_string),
            scroll_offset,
        };
        let Some(path) = self.path.as_ref() else {
            return;
        };
        if let Some(parent) = path.parent() {
            if fs::create_dir_all(parent).is_err() {
                return;
            }
        }
        let _ = fs::write(path, render_session(&self.state));
    }
}

/// Serialize to the `key=value` line format. Omits the file line when unset.
fn render_session(state: &SessionState) -> String {
    let mut out = String::new();
    if let Some(file) = &state.current_file {
        out.push_str("current_file=");
        out.push_str(file);
        out.push('\n');
    }
    out.push_str(&format!("scroll={}\n", state.scroll_offset));
    out
}

/// Parse the `key=value` line format, ignoring unknown or malformed lines.
fn parse_session(raw: &str) -> SessionState {
    let mut state = SessionState::default();
    for line in raw.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "current_file" => {
                let value = value.trim();
                if !value.is_empty() {
                    state.current_file = Some(value.to_string());
                }
            }
            "scroll" => {
                if let Ok(offset) = value.trim().parse::<usize>() {
                    state.scroll_offset = offset;
                }
            }
            _ => {}
        }
    }
    state
}

#[cfg(test)]
mod tests {
    use super::{SessionState, parse_session, render_session};

    #[test]
    fn round_trips_file_and_scroll() {
        let state = SessionState {
            current_file: Some("src/main.rs".to_string()),
            scroll_offset: 42,
        };
        let parsed = parse_session(&render_session(&state));
        assert_eq!(parsed, state);
    }

    #[test]
    fn ignores_malformed_and_unknown_lines() {
        let parsed = parse_session("garbage\nscroll=not-a-number\nunknown=x\ncurrent_file=a.rs\n");
        // Bad scroll falls back to the default; the valid file line is kept.
        assert_eq!(parsed.current_file.as_deref(), Some("a.rs"));
        assert_eq!(parsed.scroll_offset, 0);
    }

    #[test]
    fn empty_input_yields_default() {
        assert_eq!(parse_session(""), SessionState::default());
    }

    #[test]
    fn render_omits_unset_file() {
        let rendered = render_session(&SessionState {
            current_file: None,
            scroll_offset: 7,
        });
        assert!(!rendered.contains("current_file"));
        assert!(rendered.contains("scroll=7"));
    }
}

//! User configuration: the `[ui]` section (persistent defaults that CLI flags
//! override) and `[keybindings]` (per-action key overrides layered over the
//! built-in defaults). [`Action`] enumerates every bindable command.

use std::{
    collections::HashMap,
    env, fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Action {
    Quit,
    PreviousFile,
    NextFile,
    ScrollUp,
    ScrollDown,
    PageUp,
    PageDown,
    Top,
    Bottom,
    Search,
    NextMatch,
    PreviousMatch,
    NextHunk,
    PreviousHunk,
    ToggleReviewed,
    Refresh,
    ToggleView,
    ToggleTree,
    ToggleFolds,
    OpenEditor,
    CopyPath,
    GotoFile,
    Help,
    ExpandFold,
    TreeNarrower,
    TreeWider,
    SplitLeft,
    SplitRight,
    ToggleLog,
    AddNote,
    ExportNotes,
    BrowseCommits,
    ScopeBack,
}

/// One row of the single source of truth for keybindable actions: the
/// canonical config name, the built-in default key(s), and the help text.
///
/// [`ACTIONS`] holds one row per [`Action`] variant. The defaults
/// ([`KeyBindings::default`]), the config parser ([`parse_action`]), and the
/// key-lookup precedence ([`KeyBindings::action_for_key`]) are all derived from
/// this table rather than maintained as separate hand-synced lists.
pub(crate) struct ActionMeta {
    pub(crate) action: Action,
    /// Canonical name used in the `[keybindings]` config section.
    pub(crate) name: &'static str,
    /// Default key binding(s), in priority order (first is the primary label).
    pub(crate) default_keys: &'static [&'static str],
    /// Help text shown in the help overlay. Consumed by the help-rendering
    /// items that build on this table; only the tests read it today.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) help: &'static str,
}

impl Action {
    /// Look up this action's metadata row in [`ACTIONS`].
    ///
    /// The `match` is exhaustive on purpose: adding an [`Action`] variant
    /// without a corresponding [`ACTIONS`] row is a compile error, which keeps
    /// the enum and the table in lock-step. The returned index points into
    /// [`ACTIONS`], where the row's `action` field equals `self`.
    const fn meta_index(self) -> usize {
        match self {
            Action::Quit => 0,
            Action::PreviousFile => 1,
            Action::NextFile => 2,
            Action::ScrollUp => 3,
            Action::ScrollDown => 4,
            Action::PageUp => 5,
            Action::PageDown => 6,
            Action::Top => 7,
            Action::Bottom => 8,
            Action::Search => 9,
            Action::NextMatch => 10,
            Action::PreviousMatch => 11,
            Action::NextHunk => 12,
            Action::PreviousHunk => 13,
            Action::ToggleReviewed => 14,
            Action::Refresh => 15,
            Action::ToggleView => 16,
            Action::ToggleTree => 17,
            Action::ToggleFolds => 18,
            Action::OpenEditor => 19,
            Action::CopyPath => 20,
            Action::GotoFile => 21,
            Action::Help => 22,
            Action::ExpandFold => 23,
            Action::TreeNarrower => 24,
            Action::TreeWider => 25,
            Action::SplitLeft => 26,
            Action::SplitRight => 27,
            Action::ToggleLog => 28,
            Action::AddNote => 29,
            Action::ExportNotes => 30,
            Action::BrowseCommits => 31,
            Action::ScopeBack => 32,
        }
    }

    /// The metadata row for this action. Reserved for table-driven help and
    /// label rendering; only the tests use it today.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn meta(self) -> &'static ActionMeta {
        &ACTIONS[self.meta_index()]
    }
}

/// Single source of truth for every keybindable action.
///
/// Row order is the precedence order used by [`KeyBindings::action_for_key`]
/// and the help overlay. Each row's index must match the
/// [`Action::meta_index`] mapping above; the `meta_index_round_trips` test
/// guards this invariant.
pub(crate) const ACTIONS: &[ActionMeta] = &[
    ActionMeta {
        action: Action::Quit,
        name: "quit",
        default_keys: &["q", "Q"],
        help: "quit",
    },
    ActionMeta {
        action: Action::PreviousFile,
        name: "previous_file",
        default_keys: &["h", "left", "backtab"],
        help: "previous file",
    },
    ActionMeta {
        action: Action::NextFile,
        name: "next_file",
        default_keys: &["l", "right", "tab"],
        help: "next file",
    },
    ActionMeta {
        action: Action::ScrollUp,
        name: "scroll_up",
        default_keys: &["k", "up"],
        help: "scroll up",
    },
    ActionMeta {
        action: Action::ScrollDown,
        name: "scroll_down",
        default_keys: &["j", "down"],
        help: "scroll down",
    },
    ActionMeta {
        action: Action::PageUp,
        name: "page_up",
        default_keys: &["ctrl-u", "pageup"],
        help: "page up",
    },
    ActionMeta {
        action: Action::PageDown,
        name: "page_down",
        default_keys: &["ctrl-d", "pagedown"],
        help: "page down",
    },
    ActionMeta {
        action: Action::Top,
        name: "top",
        default_keys: &["g", "home"],
        help: "top of file",
    },
    ActionMeta {
        action: Action::Bottom,
        name: "bottom",
        default_keys: &["G", "end"],
        help: "bottom of file",
    },
    ActionMeta {
        action: Action::Search,
        name: "search",
        default_keys: &["/"],
        help: "search in diff",
    },
    ActionMeta {
        action: Action::NextMatch,
        name: "next_match",
        default_keys: &["n"],
        help: "next match",
    },
    ActionMeta {
        action: Action::PreviousMatch,
        name: "previous_match",
        default_keys: &["N"],
        help: "previous match",
    },
    ActionMeta {
        action: Action::NextHunk,
        name: "next_hunk",
        default_keys: &["]", "}"],
        help: "next hunk",
    },
    ActionMeta {
        action: Action::PreviousHunk,
        name: "previous_hunk",
        default_keys: &["[", "{"],
        help: "previous hunk",
    },
    ActionMeta {
        action: Action::ToggleReviewed,
        name: "toggle_reviewed",
        default_keys: &["r"],
        help: "toggle reviewed (advances to next unreviewed)",
    },
    ActionMeta {
        action: Action::Refresh,
        name: "refresh",
        default_keys: &["R"],
        help: "refresh the diff",
    },
    ActionMeta {
        action: Action::ToggleView,
        name: "toggle_view",
        default_keys: &["s"],
        help: "toggle unified / side-by-side view",
    },
    ActionMeta {
        action: Action::ToggleTree,
        name: "toggle_tree",
        default_keys: &["e"],
        help: "toggle the file tree",
    },
    ActionMeta {
        action: Action::ToggleFolds,
        name: "toggle_folds",
        default_keys: &["z"],
        help: "toggle folds",
    },
    ActionMeta {
        action: Action::OpenEditor,
        name: "open_editor",
        default_keys: &["o"],
        help: "open file in editor at visible line",
    },
    ActionMeta {
        action: Action::CopyPath,
        name: "copy_path",
        default_keys: &["y"],
        help: "copy file path",
    },
    ActionMeta {
        action: Action::GotoFile,
        name: "goto_file",
        default_keys: &["f", "t"],
        help: "fuzzy go-to-file",
    },
    ActionMeta {
        action: Action::Help,
        name: "help",
        default_keys: &["?"],
        help: "show help",
    },
    ActionMeta {
        action: Action::ExpandFold,
        name: "expand_fold",
        default_keys: &["enter"],
        help: "expand fold",
    },
    ActionMeta {
        action: Action::TreeNarrower,
        name: "tree_narrower",
        default_keys: &["<"],
        help: "make the tree narrower",
    },
    ActionMeta {
        action: Action::TreeWider,
        name: "tree_wider",
        default_keys: &[">"],
        help: "make the tree wider",
    },
    ActionMeta {
        action: Action::SplitLeft,
        name: "split_left",
        default_keys: &["alt-left"],
        help: "move the split left",
    },
    ActionMeta {
        action: Action::SplitRight,
        name: "split_right",
        default_keys: &["alt-right"],
        help: "move the split right",
    },
    ActionMeta {
        action: Action::ToggleLog,
        name: "toggle_log",
        default_keys: &["L"],
        help: "toggle the log",
    },
    ActionMeta {
        action: Action::AddNote,
        name: "add_note",
        default_keys: &["c"],
        help: "add a note",
    },
    ActionMeta {
        action: Action::ExportNotes,
        name: "export_notes",
        default_keys: &["ctrl-n"],
        help: "export notes",
    },
    ActionMeta {
        action: Action::BrowseCommits,
        name: "browse_commits",
        default_keys: &["b"],
        help: "browse commits in the comparison range",
    },
    ActionMeta {
        action: Action::ScopeBack,
        name: "scope_back",
        default_keys: &["backspace", "-"],
        help: "back to the previous scope",
    },
];

#[derive(Clone, Debug, Eq, PartialEq)]
struct KeyBinding {
    code: KeyCode,
    modifiers: KeyModifiers,
}

impl KeyBinding {
    fn matches(&self, key: KeyEvent) -> bool {
        if self.code != key.code {
            return false;
        }

        let key_required = key
            .modifiers
            .intersection(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let binding_required = self
            .modifiers
            .intersection(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if key_required != binding_required {
            return false;
        }

        if matches!(self.code, KeyCode::Char(ch) if ch.is_ascii_uppercase()) {
            return true;
        }

        key.modifiers.contains(KeyModifiers::SHIFT) == self.modifiers.contains(KeyModifiers::SHIFT)
    }

    fn label(&self) -> String {
        let mut parts = Vec::new();
        if self.modifiers.contains(KeyModifiers::CONTROL) {
            parts.push("ctrl".to_string());
        }
        if self.modifiers.contains(KeyModifiers::ALT) {
            parts.push("alt".to_string());
        }
        if self.modifiers.contains(KeyModifiers::SHIFT)
            && !matches!(self.code, KeyCode::Char(ch) if ch.is_ascii_uppercase())
        {
            parts.push("shift".to_string());
        }

        parts.push(match self.code {
            KeyCode::Backspace => "backspace".to_string(),
            KeyCode::Enter => "enter".to_string(),
            KeyCode::Left => "left".to_string(),
            KeyCode::Right => "right".to_string(),
            KeyCode::Up => "up".to_string(),
            KeyCode::Down => "down".to_string(),
            KeyCode::Home => "home".to_string(),
            KeyCode::End => "end".to_string(),
            KeyCode::PageUp => "pageup".to_string(),
            KeyCode::PageDown => "pagedown".to_string(),
            KeyCode::Esc => "esc".to_string(),
            KeyCode::Char(ch) => ch.to_string(),
            _ => "?".to_string(),
        });

        parts.join("-")
    }
}

/// `[ui]` section of config.toml — persistent defaults that CLI flags
/// override. All optional so the file only states what it changes.
#[derive(Clone, Debug, Default)]
pub(crate) struct UiConfig {
    pub(crate) unified: Option<bool>,
    pub(crate) tree: Option<bool>,
    pub(crate) tree_width: Option<usize>,
    pub(crate) split_percent: Option<usize>,
    pub(crate) fold: Option<bool>,
    pub(crate) watch: Option<bool>,
}

fn parse_bool(value: &str) -> Result<bool> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => bail!("expected true or false, got {value}"),
    }
}

fn apply_ui_setting(ui: &mut UiConfig, name: &str, value: &str) -> Result<()> {
    // Values may be naturally quoted (TOML-style). Strip surrounding quotes
    // uniformly so booleans/numbers accept `"true"` / `"24"` the same way the
    // string-valued `view` setting does.
    let value = value.trim_matches('"');
    match name {
        "view" => match value {
            "unified" => ui.unified = Some(true),
            "side-by-side" => ui.unified = Some(false),
            other => bail!("unknown view {other} (expected unified or side-by-side)"),
        },
        "tree" => ui.tree = Some(parse_bool(value)?),
        "tree_width" => ui.tree_width = Some(value.parse().context("tree_width must be a number")?),
        "split_percent" => {
            ui.split_percent = Some(value.parse().context("split_percent must be a number")?)
        }
        "fold" => ui.fold = Some(parse_bool(value)?),
        "watch" => ui.watch = Some(parse_bool(value)?),
        other => bail!("unknown ui setting {other}"),
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub(crate) struct KeyBindings {
    bindings_by_action: HashMap<Action, Vec<KeyBinding>>,
}

impl Default for KeyBindings {
    fn default() -> Self {
        let bindings_by_action = ACTIONS
            .iter()
            .map(|meta| (meta.action, parse_default_bindings(meta.default_keys)))
            .collect();

        Self { bindings_by_action }
    }
}

impl KeyBindings {
    pub(crate) fn load(config_path: Option<&Path>, skip_config: bool) -> Result<(Self, UiConfig)> {
        let mut keybindings = Self::default();
        let mut ui = UiConfig::default();
        if skip_config {
            return Ok((keybindings, ui));
        }

        let Some(path) = config_path
            .map(Path::to_path_buf)
            .or_else(default_config_path)
        else {
            return Ok((keybindings, ui));
        };

        if !path.exists() {
            if config_path.is_some() {
                bail!("config file does not exist: {}", path.display());
            }
            return Ok((keybindings, ui));
        }

        let contents = fs::read_to_string(&path)
            .with_context(|| format!("failed to read config file {}", path.display()))?;
        apply_config(&mut keybindings, &mut ui, &contents)
            .with_context(|| format!("failed to parse config file {}", path.display()))?;

        Ok((keybindings, ui))
    }

    pub(crate) fn action_for_key(&self, key: KeyEvent) -> Option<Action> {
        ACTIONS.iter().map(|meta| meta.action).find(|action| {
            self.bindings_by_action
                .get(action)
                .is_some_and(|bindings| bindings.iter().any(|binding| binding.matches(key)))
        })
    }

    pub(crate) fn primary_label_for_action(&self, action: Action) -> String {
        self.bindings_by_action
            .get(&action)
            .and_then(|bindings| bindings.first())
            .map(KeyBinding::label)
            .unwrap_or_else(|| "?".to_string())
    }
}

fn default_config_path() -> Option<PathBuf> {
    if let Some(config_home) = env::var_os("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(config_home).join("scry/config.toml"));
    }

    env::var_os("HOME").map(|home| PathBuf::from(home).join(".config/scry/config.toml"))
}

fn apply_config(keybindings: &mut KeyBindings, ui: &mut UiConfig, contents: &str) -> Result<()> {
    #[derive(PartialEq)]
    enum Section {
        None,
        Keybindings,
        Ui,
    }
    let mut section = Section::None;

    for (line_index, raw_line) in contents.lines().enumerate() {
        let line_number = line_index + 1;
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }

        if line.starts_with('[') && line.ends_with(']') {
            section = match line {
                "[keybindings]" => Section::Keybindings,
                "[ui]" => Section::Ui,
                _ => Section::None,
            };
            continue;
        }

        if section == Section::None {
            continue;
        }

        let Some((raw_name, raw_value)) = line.split_once('=') else {
            bail!("line {line_number}: expected key = value");
        };
        let name = raw_name.trim();
        let value = raw_value.trim();

        match section {
            Section::Keybindings => {
                let action = parse_action(name)
                    .with_context(|| format!("line {line_number}: unknown keybinding action"))?;
                let binding = parse_quoted_binding(value)
                    .with_context(|| format!("line {line_number}: invalid binding value"))?;
                keybindings.set_action_binding(action, binding);
            }
            Section::Ui => {
                apply_ui_setting(ui, name, value)
                    .with_context(|| format!("line {line_number}: invalid ui setting"))?;
            }
            Section::None => unreachable!(),
        }
    }

    Ok(())
}

impl KeyBindings {
    fn set_action_binding(&mut self, action: Action, binding: KeyBinding) {
        for (existing_action, existing_bindings) in &mut self.bindings_by_action {
            if *existing_action != action {
                existing_bindings.retain(|existing_binding| existing_binding != &binding);
            }
        }

        self.bindings_by_action.insert(action, vec![binding]);
    }
}

fn strip_comment(line: &str) -> &str {
    let mut in_string = false;
    for (index, ch) in line.char_indices() {
        match ch {
            '"' => in_string = !in_string,
            '#' if !in_string => return &line[..index],
            _ => {}
        }
    }
    line
}

fn parse_action(name: &str) -> Result<Action> {
    ACTIONS
        .iter()
        .find(|meta| meta.name == name)
        .map(|meta| meta.action)
        .ok_or_else(|| anyhow::anyhow!("{name}"))
}

fn parse_quoted_binding(value: &str) -> Result<KeyBinding> {
    if value.len() < 2 || !value.starts_with('"') || !value.ends_with('"') {
        bail!("binding must be a quoted string");
    }

    parse_key_binding(&value[1..value.len() - 1])
}

fn parse_default_bindings(values: &[&str]) -> Vec<KeyBinding> {
    values
        .iter()
        .map(|value| parse_key_binding(value).expect("default keybinding should parse"))
        .collect()
}

fn parse_key_binding(value: &str) -> Result<KeyBinding> {
    // '-' doubles as the modifier separator, so a lone "-" (the scope-back
    // default) would otherwise split into two empty segments.
    if value.trim() == "-" {
        return Ok(KeyBinding {
            code: KeyCode::Char('-'),
            modifiers: KeyModifiers::empty(),
        });
    }

    let mut modifiers = KeyModifiers::empty();
    let mut key_part = None;

    for part in value.split('-') {
        let normalized = part.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "ctrl" | "control" => modifiers.insert(KeyModifiers::CONTROL),
            "alt" | "option" => modifiers.insert(KeyModifiers::ALT),
            "shift" => modifiers.insert(KeyModifiers::SHIFT),
            "" => bail!("empty keybinding segment"),
            _ if key_part.is_none() => key_part = Some(part.trim()),
            _ => bail!("only one non-modifier key is supported"),
        }
    }

    let Some(key) = key_part else {
        bail!("missing key");
    };

    let code = match key.to_ascii_lowercase().as_str() {
        "left" | "left-arrow" => KeyCode::Left,
        "right" | "right-arrow" => KeyCode::Right,
        "up" | "up-arrow" => KeyCode::Up,
        "down" | "down-arrow" => KeyCode::Down,
        "pageup" | "page-up" => KeyCode::PageUp,
        "pagedown" | "page-down" => KeyCode::PageDown,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "enter" | "return" => KeyCode::Enter,
        "esc" | "escape" => KeyCode::Esc,
        "backspace" => KeyCode::Backspace,
        "tab" => KeyCode::Tab,
        "backtab" => KeyCode::BackTab,
        _ => {
            let mut chars = key.chars();
            let Some(ch) = chars.next() else {
                bail!("missing key");
            };
            if chars.next().is_some() {
                bail!("unknown key {key}");
            }
            let ch = if modifiers.contains(KeyModifiers::SHIFT) {
                ch.to_ascii_uppercase()
            } else {
                ch
            };
            KeyCode::Char(ch)
        }
    };

    if matches!(code, KeyCode::Char(ch) if ch.is_ascii_uppercase()) {
        modifiers.insert(KeyModifiers::SHIFT);
    }
    // crossterm reports shift+tab as BackTab carrying SHIFT, so the binding
    // must too in order to match the incoming event.
    if matches!(code, KeyCode::BackTab) {
        modifiers.insert(KeyModifiers::SHIFT);
    }

    Ok(KeyBinding { code, modifiers })
}

#[cfg(test)]
mod tests {
    #[test]
    fn parse_action_supports_refresh() {
        let action = super::parse_action("refresh").expect("refresh should parse");
        assert_eq!(action, super::Action::Refresh);
    }

    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn meta_index_round_trips() {
        // Each row's position must equal its action's meta_index, otherwise
        // Action::meta() returns the wrong row. Also asserts meta() resolves
        // back to the same action and carries non-empty help text.
        for (index, meta) in ACTIONS.iter().enumerate() {
            assert_eq!(
                meta.action.meta_index(),
                index,
                "ACTIONS[{index}] has action {:?} whose meta_index is {}",
                meta.action,
                meta.action.meta_index()
            );
            let resolved = meta.action.meta();
            assert_eq!(resolved.action, meta.action);
            assert!(
                !resolved.help.is_empty(),
                "{:?} has empty help",
                meta.action
            );
        }
    }

    #[test]
    fn every_default_key_parses() {
        // Guards against a table row carrying a key string the parser rejects;
        // KeyBindings::default() would otherwise panic at startup.
        let _ = KeyBindings::default();
        for meta in ACTIONS {
            for key in meta.default_keys {
                parse_key_binding(key)
                    .unwrap_or_else(|err| panic!("default key {key:?} should parse: {err}"));
            }
        }
    }

    #[test]
    fn default_keybindings_include_ctrl_page_navigation() {
        let bindings = KeyBindings::default();

        assert_eq!(
            bindings.action_for_key(key(KeyCode::Char('u'), KeyModifiers::CONTROL)),
            Some(Action::PageUp)
        );
        assert_eq!(
            bindings.action_for_key(key(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            Some(Action::PageDown)
        );
    }

    #[test]
    fn ui_section_parses_and_keybindings_still_apply() {
        let mut bindings = KeyBindings::default();
        let mut ui = super::UiConfig::default();
        apply_config(
            &mut bindings,
            &mut ui,
            r#"
            [ui]
            view = "unified"
            tree = true
            tree_width = 24
            split_percent = 40
            fold = false
            [keybindings]
            page_down = "J"
            "#,
        )
        .expect("config should parse");

        assert_eq!(ui.unified, Some(true));
        assert_eq!(ui.tree, Some(true));
        assert_eq!(ui.tree_width, Some(24));
        assert_eq!(ui.split_percent, Some(40));
        assert_eq!(ui.fold, Some(false));
        assert_eq!(ui.watch, None);
        assert_eq!(
            bindings.action_for_key(key(KeyCode::Char('J'), KeyModifiers::SHIFT)),
            Some(Action::PageDown)
        );
    }

    #[test]
    fn ui_section_accepts_quoted_bool_and_numeric_values() {
        let mut ui = super::UiConfig::default();
        apply_config(
            &mut KeyBindings::default(),
            &mut ui,
            r#"
            [ui]
            tree = "true"
            tree_width = "24"
            fold = "false"
            "#,
        )
        .expect("quoted ui values should parse");

        assert_eq!(ui.tree, Some(true));
        assert_eq!(ui.tree_width, Some(24));
        assert_eq!(ui.fold, Some(false));
    }

    #[test]
    fn config_can_replace_page_bindings_with_shifted_letters() {
        let mut bindings = KeyBindings::default();
        apply_config(
            &mut bindings,
            &mut UiConfig::default(),
            r#"
            [keybindings]
            page_up = "K"
            page_down = "J"
            "#,
        )
        .expect("config should parse");

        assert_eq!(
            bindings.action_for_key(key(KeyCode::Char('K'), KeyModifiers::SHIFT)),
            Some(Action::PageUp)
        );
        assert_eq!(
            bindings.action_for_key(key(KeyCode::Char('J'), KeyModifiers::SHIFT)),
            Some(Action::PageDown)
        );
        assert_eq!(
            bindings.action_for_key(key(KeyCode::Char('u'), KeyModifiers::CONTROL)),
            None
        );
    }

    #[test]
    fn config_keeps_unspecified_defaults() {
        let mut bindings = KeyBindings::default();
        apply_config(
            &mut bindings,
            &mut UiConfig::default(),
            r#"
            [keybindings]
            page_down = "J"
            "#,
        )
        .expect("config should parse");

        assert_eq!(
            bindings.action_for_key(key(KeyCode::Char('k'), KeyModifiers::empty())),
            Some(Action::ScrollUp)
        );
    }

    #[test]
    fn configured_binding_takes_key_from_default_action() {
        let mut bindings = KeyBindings::default();
        apply_config(
            &mut bindings,
            &mut UiConfig::default(),
            r#"
            [keybindings]
            page_down = "j"
            "#,
        )
        .expect("config should parse");

        assert_eq!(
            bindings.action_for_key(key(KeyCode::Char('j'), KeyModifiers::empty())),
            Some(Action::PageDown)
        );
    }

    #[test]
    fn primary_label_uses_configured_binding() {
        let mut bindings = KeyBindings::default();
        apply_config(
            &mut bindings,
            &mut UiConfig::default(),
            r#"
            [keybindings]
            page_down = "J"
            previous_file = "alt-left"
            "#,
        )
        .expect("config should parse");

        assert_eq!(bindings.primary_label_for_action(Action::PageDown), "J");
        assert_eq!(
            bindings.primary_label_for_action(Action::PreviousFile),
            "alt-left"
        );
    }

    #[test]
    fn strip_comment_ignores_hash_inside_quoted_value() {
        assert_eq!(strip_comment("key = value # comment"), "key = value ");
        // A '#' inside a quoted string is part of the value, not a comment.
        assert_eq!(strip_comment(r#"key = "a#b""#), r#"key = "a#b""#);
        assert_eq!(strip_comment(r#"key = "a#b" # c"#), r#"key = "a#b" "#);
        assert_eq!(strip_comment("# whole line"), "");
        assert_eq!(strip_comment("no comment here"), "no comment here");
    }
}

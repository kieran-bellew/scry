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
        let mut bindings_by_action = HashMap::new();

        bindings_by_action.insert(Action::Quit, parse_default_bindings(&["q", "Q"]));
        bindings_by_action.insert(
            Action::PreviousFile,
            parse_default_bindings(&["h", "left", "backtab"]),
        );
        bindings_by_action.insert(
            Action::NextFile,
            parse_default_bindings(&["l", "right", "tab"]),
        );
        bindings_by_action.insert(Action::ScrollUp, parse_default_bindings(&["k", "up"]));
        bindings_by_action.insert(Action::ScrollDown, parse_default_bindings(&["j", "down"]));
        bindings_by_action.insert(
            Action::PageUp,
            parse_default_bindings(&["ctrl-u", "pageup"]),
        );
        bindings_by_action.insert(
            Action::PageDown,
            parse_default_bindings(&["ctrl-d", "pagedown"]),
        );
        bindings_by_action.insert(Action::Top, parse_default_bindings(&["g", "home"]));
        bindings_by_action.insert(Action::Bottom, parse_default_bindings(&["G", "end"]));
        bindings_by_action.insert(Action::Search, parse_default_bindings(&["/"]));
        bindings_by_action.insert(Action::NextMatch, parse_default_bindings(&["n"]));
        bindings_by_action.insert(Action::PreviousMatch, parse_default_bindings(&["N"]));
        bindings_by_action.insert(Action::NextHunk, parse_default_bindings(&["]", "}"]));
        bindings_by_action.insert(Action::PreviousHunk, parse_default_bindings(&["[", "{"]));
        bindings_by_action.insert(Action::ToggleReviewed, parse_default_bindings(&["r"]));
        bindings_by_action.insert(Action::Refresh, parse_default_bindings(&["R"]));
        bindings_by_action.insert(Action::ToggleView, parse_default_bindings(&["s"]));
        bindings_by_action.insert(Action::ToggleTree, parse_default_bindings(&["e"]));
        bindings_by_action.insert(Action::ToggleFolds, parse_default_bindings(&["z"]));
        bindings_by_action.insert(Action::OpenEditor, parse_default_bindings(&["o"]));
        bindings_by_action.insert(Action::CopyPath, parse_default_bindings(&["y"]));
        bindings_by_action.insert(Action::GotoFile, parse_default_bindings(&["f", "t"]));
        bindings_by_action.insert(Action::Help, parse_default_bindings(&["?"]));
        bindings_by_action.insert(Action::ExpandFold, parse_default_bindings(&["enter"]));
        bindings_by_action.insert(Action::TreeNarrower, parse_default_bindings(&["<"]));
        bindings_by_action.insert(Action::TreeWider, parse_default_bindings(&[">"]));
        bindings_by_action.insert(Action::SplitLeft, parse_default_bindings(&["alt-left"]));
        bindings_by_action.insert(Action::SplitRight, parse_default_bindings(&["alt-right"]));
        bindings_by_action.insert(Action::ToggleLog, parse_default_bindings(&["L"]));
        bindings_by_action.insert(Action::AddNote, parse_default_bindings(&["c"]));
        bindings_by_action.insert(Action::ExportNotes, parse_default_bindings(&["ctrl-n"]));
        bindings_by_action.insert(Action::BrowseCommits, parse_default_bindings(&["b"]));
        bindings_by_action.insert(
            Action::ScopeBack,
            parse_default_bindings(&["backspace", "-"]),
        );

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
        ACTION_ORDER.iter().copied().find(|action| {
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

const ACTION_ORDER: &[Action] = &[
    Action::Quit,
    Action::PreviousFile,
    Action::NextFile,
    Action::ScrollUp,
    Action::ScrollDown,
    Action::PageUp,
    Action::PageDown,
    Action::Top,
    Action::Bottom,
    Action::Search,
    Action::NextMatch,
    Action::PreviousMatch,
    Action::NextHunk,
    Action::PreviousHunk,
    Action::ToggleReviewed,
    Action::Refresh,
    Action::ToggleView,
    Action::ToggleTree,
    Action::ToggleFolds,
    Action::OpenEditor,
    Action::CopyPath,
    Action::GotoFile,
    Action::Help,
    Action::ExpandFold,
    Action::TreeNarrower,
    Action::TreeWider,
    Action::SplitLeft,
    Action::SplitRight,
    Action::ToggleLog,
    Action::AddNote,
    Action::ExportNotes,
    Action::BrowseCommits,
    Action::ScopeBack,
];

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
    match name {
        "quit" => Ok(Action::Quit),
        "previous_file" => Ok(Action::PreviousFile),
        "next_file" => Ok(Action::NextFile),
        "scroll_up" => Ok(Action::ScrollUp),
        "scroll_down" => Ok(Action::ScrollDown),
        "page_up" => Ok(Action::PageUp),
        "page_down" => Ok(Action::PageDown),
        "top" => Ok(Action::Top),
        "bottom" => Ok(Action::Bottom),
        "search" => Ok(Action::Search),
        "next_match" => Ok(Action::NextMatch),
        "previous_match" => Ok(Action::PreviousMatch),
        "next_hunk" => Ok(Action::NextHunk),
        "previous_hunk" => Ok(Action::PreviousHunk),
        "toggle_reviewed" => Ok(Action::ToggleReviewed),
        "refresh" => Ok(Action::Refresh),
        "toggle_view" => Ok(Action::ToggleView),
        "toggle_tree" => Ok(Action::ToggleTree),
        "toggle_folds" => Ok(Action::ToggleFolds),
        "open_editor" => Ok(Action::OpenEditor),
        "copy_path" => Ok(Action::CopyPath),
        "goto_file" => Ok(Action::GotoFile),
        "help" => Ok(Action::Help),
        "expand_fold" => Ok(Action::ExpandFold),
        "tree_narrower" => Ok(Action::TreeNarrower),
        "tree_wider" => Ok(Action::TreeWider),
        "split_left" => Ok(Action::SplitLeft),
        "split_right" => Ok(Action::SplitRight),
        "toggle_log" => Ok(Action::ToggleLog),
        "add_note" => Ok(Action::AddNote),
        "export_notes" => Ok(Action::ExportNotes),
        "browse_commits" => Ok(Action::BrowseCommits),
        "scope_back" => Ok(Action::ScopeBack),
        _ => bail!("{name}"),
    }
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

//! User configuration: the `[ui]` section (persistent defaults that CLI flags
//! override) and `[keybindings]` (per-action key overrides layered over the
//! built-in defaults). [`Action`] enumerates every bindable command.

use std::{
    collections::HashMap,
    env, fs,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use anyhow::{Context, Result, bail};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Color;
use serde::Deserialize;
use serde::de::{self, Deserializer};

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
    ClearSearch,
    ToggleOutline,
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
    /// Help text shown in the help overlay (`render::help_lines` reads it via
    /// [`Action::meta`] for single-action rows).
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
            Action::ClearSearch => 33,
            Action::ToggleOutline => 34,
        }
    }

    /// The metadata row for this action. Drives table-based help rendering
    /// (`render::help_lines`).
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
    ActionMeta {
        action: Action::ClearSearch,
        name: "clear_search",
        // Esc already clears the search in normal mode; this exposes the same
        // action for users who want to bind an additional key. No default.
        default_keys: &[],
        help: "clear the active search",
    },
    ActionMeta {
        action: Action::ToggleOutline,
        name: "toggle_outline",
        default_keys: &["O"],
        help: "toggle the code outline (jump to a symbol)",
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
///
/// This is the domain shape consumed by the rest of the app. The TOML file is
/// deserialized into [`RawUiConfig`] (which knows the on-disk key names and the
/// `view` string vocabulary) and then converted here.
#[derive(Clone, Debug, Default)]
pub(crate) struct UiConfig {
    pub(crate) unified: Option<bool>,
    pub(crate) tree: Option<bool>,
    pub(crate) tree_width: Option<usize>,
    pub(crate) split_percent: Option<usize>,
    pub(crate) fold: Option<bool>,
    pub(crate) watch: Option<bool>,
}

/// The `view` setting's on-disk vocabulary. `unified` and `side-by-side` map to
/// the boolean `UiConfig::unified` the app actually consumes.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum ViewSetting {
    Unified,
    SideBySide,
}

/// Accept either a native TOML bool (`tree = true`) or a quoted string
/// (`tree = "true"`). The string form predates the toml+serde migration and is
/// kept for backwards compatibility with existing config files.
fn deserialize_lenient_bool<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum BoolOrString {
        Bool(bool),
        String(String),
    }

    match Option::<BoolOrString>::deserialize(deserializer)? {
        None => Ok(None),
        Some(BoolOrString::Bool(value)) => Ok(Some(value)),
        Some(BoolOrString::String(value)) => match value.as_str() {
            "true" => Ok(Some(true)),
            "false" => Ok(Some(false)),
            other => Err(de::Error::custom(format!(
                "expected true or false, got {other}"
            ))),
        },
    }
}

/// Accept either a native TOML integer (`tree_width = 24`) or a quoted string
/// (`tree_width = "24"`). String form kept for backwards compatibility.
fn deserialize_lenient_usize<'de, D>(deserializer: D) -> Result<Option<usize>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum UsizeOrString {
        Usize(usize),
        String(String),
    }

    match Option::<UsizeOrString>::deserialize(deserializer)? {
        None => Ok(None),
        Some(UsizeOrString::Usize(value)) => Ok(Some(value)),
        Some(UsizeOrString::String(value)) => value
            .parse()
            .map(Some)
            .map_err(|_| de::Error::custom(format!("expected a number, got {value}"))),
    }
}

/// Serde view of the `[ui]` section. `deny_unknown_fields` turns a misspelled
/// key (`treee = true`) into a hard error instead of a silent no-op.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawUiConfig {
    #[serde(default)]
    view: Option<ViewSetting>,
    #[serde(default, deserialize_with = "deserialize_lenient_bool")]
    tree: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_lenient_usize")]
    tree_width: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_lenient_usize")]
    split_percent: Option<usize>,
    #[serde(default, deserialize_with = "deserialize_lenient_bool")]
    fold: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_lenient_bool")]
    watch: Option<bool>,
}

impl From<RawUiConfig> for UiConfig {
    fn from(raw: RawUiConfig) -> Self {
        UiConfig {
            unified: raw.view.map(|view| matches!(view, ViewSetting::Unified)),
            tree: raw.tree,
            tree_width: raw.tree_width,
            split_percent: raw.split_percent,
            fold: raw.fold,
            watch: raw.watch,
        }
    }
}

/// Top-level serde view of `config.toml`. `deny_unknown_fields` rejects a
/// misspelled or unsupported `[section]` instead of silently ignoring it.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default)]
    ui: RawUiConfig,
    #[serde(default)]
    theme: RawThemeConfig,
    #[serde(default)]
    keybindings: HashMap<String, RawBinding>,
}

/// Per-field color overrides for the resolved `UiTheme`, parsed from the
/// `[theme]` config section. Each field is `Option`: a `Some` replaces that
/// one semantic color; a `None` falls through to the env-resolved dark/light
/// (or colorblind) default.
///
/// This type is owned by `config` rather than `render::theme` because the
/// private `render::theme` module is unreachable from this top-level module,
/// while `config` is reachable from `theme` — so the override data flows
/// `config` → `theme` (see [`configured_theme_overrides`] and
/// `render::theme`'s `UI_THEME` resolver). The fields mirror the `UiTheme`
/// semantic shape with the sub-structs flattened (`status_*`, `search_*`,
/// `diff_*`).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct UiThemeOverrides {
    pub(crate) accent: Option<Color>,
    pub(crate) chrome: Option<Color>,
    pub(crate) selected_bg: Option<Color>,
    pub(crate) reviewed: Option<Color>,
    pub(crate) gutter: Option<Color>,
    pub(crate) status_added: Option<Color>,
    pub(crate) status_deleted: Option<Color>,
    pub(crate) status_renamed: Option<Color>,
    pub(crate) status_modified: Option<Color>,
    pub(crate) search_match_bg: Option<Color>,
    pub(crate) search_match_fg: Option<Color>,
    pub(crate) diff_del_bg: Option<Color>,
    pub(crate) diff_add_bg: Option<Color>,
    pub(crate) diff_del_bg_focused: Option<Color>,
    pub(crate) diff_add_bg_focused: Option<Color>,
    pub(crate) diff_del_emphasis: Option<Color>,
    pub(crate) diff_add_emphasis: Option<Color>,
}

impl UiThemeOverrides {
    /// True when no field is set (the `[theme]` section was absent or empty),
    /// so the resolver can keep the env-only default unchanged.
    fn is_empty(&self) -> bool {
        *self == UiThemeOverrides::default()
    }
}

impl PartialEq for UiThemeOverrides {
    fn eq(&self, other: &Self) -> bool {
        // ratatui::Color is PartialEq; derive would need it on every field, but
        // Option<Color> already is. A field-by-field comparison keeps the
        // is_empty() default check honest without deriving on a foreign type.
        self.accent == other.accent
            && self.chrome == other.chrome
            && self.selected_bg == other.selected_bg
            && self.reviewed == other.reviewed
            && self.gutter == other.gutter
            && self.status_added == other.status_added
            && self.status_deleted == other.status_deleted
            && self.status_renamed == other.status_renamed
            && self.status_modified == other.status_modified
            && self.search_match_bg == other.search_match_bg
            && self.search_match_fg == other.search_match_fg
            && self.diff_del_bg == other.diff_del_bg
            && self.diff_add_bg == other.diff_add_bg
            && self.diff_del_bg_focused == other.diff_del_bg_focused
            && self.diff_add_bg_focused == other.diff_add_bg_focused
            && self.diff_del_emphasis == other.diff_del_emphasis
            && self.diff_add_emphasis == other.diff_add_emphasis
    }
}

/// Parse a `[theme]` color value into a ratatui [`Color`].
///
/// Accepts a `#rrggbb` (or `#rgb`) hex string → `Color::Rgb`, or one of the
/// named ANSI colors (`black`, `red`, `green`, `yellow`, `blue`, `magenta`,
/// `cyan`, `white`, `gray`/`grey`, the `bright-*`/`light-*` variants, and
/// `reset`). Names are case-insensitive. Anything else is a hard error so a
/// typo surfaces at config-load time.
fn parse_color(value: &str) -> Result<Color> {
    let trimmed = value.trim();
    if let Some(hex) = trimmed.strip_prefix('#') {
        return parse_hex_color(hex)
            .with_context(|| format!("invalid hex color {trimmed:?} (expected #rrggbb or #rgb)"));
    }

    let named = match trimmed.to_ascii_lowercase().as_str() {
        "black" => Color::Black,
        "red" => Color::Red,
        "green" => Color::Green,
        "yellow" => Color::Yellow,
        "blue" => Color::Blue,
        "magenta" => Color::Magenta,
        "cyan" => Color::Cyan,
        "white" => Color::White,
        "gray" | "grey" | "darkgray" | "dark-gray" | "dark-grey" => Color::DarkGray,
        "bright-black" | "light-black" => Color::DarkGray,
        "bright-red" | "light-red" => Color::LightRed,
        "bright-green" | "light-green" => Color::LightGreen,
        "bright-yellow" | "light-yellow" => Color::LightYellow,
        "bright-blue" | "light-blue" => Color::LightBlue,
        "bright-magenta" | "light-magenta" => Color::LightMagenta,
        "bright-cyan" | "light-cyan" => Color::LightCyan,
        "bright-white" | "light-white" => Color::White,
        "reset" => Color::Reset,
        other => bail!("unknown color {other:?} (use #rrggbb hex or a named ANSI color)"),
    };
    Ok(named)
}

/// Parse the digits after the leading `#` of a hex color: 6 digits → 8-bit
/// channels, 3 digits → expanded shorthand (`f0a` → `ff00aa`).
fn parse_hex_color(hex: &str) -> Result<Color> {
    let bytes = match hex.len() {
        6 => {
            let r = u8::from_str_radix(&hex[0..2], 16)?;
            let g = u8::from_str_radix(&hex[2..4], 16)?;
            let b = u8::from_str_radix(&hex[4..6], 16)?;
            (r, g, b)
        }
        3 => {
            let expand = |c: &str| -> Result<u8> {
                let v = u8::from_str_radix(c, 16)?;
                Ok(v * 17) // 0xN -> 0xNN
            };
            (
                expand(&hex[0..1])?,
                expand(&hex[1..2])?,
                expand(&hex[2..3])?,
            )
        }
        _ => bail!("hex color must have 3 or 6 digits"),
    };
    Ok(Color::Rgb(bytes.0, bytes.1, bytes.2))
}

/// Serde view of the `[theme]` section. `deny_unknown_fields` turns a
/// misspelled key (`acent = "#fff"`) into a hard error. Every value is an
/// optional color string; conversion to [`Color`] (and its validation) happens
/// in [`UiThemeOverrides::try_from`].
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawThemeConfig {
    accent: Option<String>,
    chrome: Option<String>,
    selected_bg: Option<String>,
    reviewed: Option<String>,
    gutter: Option<String>,
    status_added: Option<String>,
    status_deleted: Option<String>,
    status_renamed: Option<String>,
    status_modified: Option<String>,
    search_match_bg: Option<String>,
    search_match_fg: Option<String>,
    diff_del_bg: Option<String>,
    diff_add_bg: Option<String>,
    diff_del_bg_focused: Option<String>,
    diff_add_bg_focused: Option<String>,
    diff_del_emphasis: Option<String>,
    diff_add_emphasis: Option<String>,
}

impl TryFrom<RawThemeConfig> for UiThemeOverrides {
    type Error = anyhow::Error;

    fn try_from(raw: RawThemeConfig) -> Result<Self> {
        // Parse each optional color string, attributing a bad value to its key.
        let parse = |key: &str, value: Option<String>| -> Result<Option<Color>> {
            value
                .map(|v| parse_color(&v).with_context(|| format!("invalid theme color for {key}")))
                .transpose()
        };

        Ok(UiThemeOverrides {
            accent: parse("accent", raw.accent)?,
            chrome: parse("chrome", raw.chrome)?,
            selected_bg: parse("selected_bg", raw.selected_bg)?,
            reviewed: parse("reviewed", raw.reviewed)?,
            gutter: parse("gutter", raw.gutter)?,
            status_added: parse("status_added", raw.status_added)?,
            status_deleted: parse("status_deleted", raw.status_deleted)?,
            status_renamed: parse("status_renamed", raw.status_renamed)?,
            status_modified: parse("status_modified", raw.status_modified)?,
            search_match_bg: parse("search_match_bg", raw.search_match_bg)?,
            search_match_fg: parse("search_match_fg", raw.search_match_fg)?,
            diff_del_bg: parse("diff_del_bg", raw.diff_del_bg)?,
            diff_add_bg: parse("diff_add_bg", raw.diff_add_bg)?,
            diff_del_bg_focused: parse("diff_del_bg_focused", raw.diff_del_bg_focused)?,
            diff_add_bg_focused: parse("diff_add_bg_focused", raw.diff_add_bg_focused)?,
            diff_del_emphasis: parse("diff_del_emphasis", raw.diff_del_emphasis)?,
            diff_add_emphasis: parse("diff_add_emphasis", raw.diff_add_emphasis)?,
        })
    }
}

/// Config-driven theme overrides, set once at config-load time and read by the
/// `render::theme` resolver. `None` (the unset state, or an empty `[theme]`
/// section) leaves the env-resolved theme in force.
static THEME_OVERRIDES: OnceLock<UiThemeOverrides> = OnceLock::new();

/// The config `[theme]` overrides, if a non-empty `[theme]` section was loaded.
/// Consumed by `render::theme`'s `UI_THEME` resolver. Returns `None` when no
/// overrides were installed, so the env-only theme is used unchanged.
pub(crate) fn configured_theme_overrides() -> Option<&'static UiThemeOverrides> {
    THEME_OVERRIDES.get()
}

/// Store the parsed `[theme]` overrides for the resolver to pick up. A no-op
/// when there is nothing to override (empty section), so `configured_theme_overrides`
/// keeps returning `None` and the env default stands. Idempotent: a second
/// call (e.g. in tests) is ignored once the slot is set.
fn install_theme_overrides(overrides: UiThemeOverrides) {
    if overrides.is_empty() {
        return;
    }
    let _ = THEME_OVERRIDES.set(overrides);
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
        let theme_overrides = apply_config(&mut keybindings, &mut ui, &contents)
            .with_context(|| format!("failed to parse config file {}", path.display()))?;
        install_theme_overrides(theme_overrides);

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

/// Parse the whole config file with toml + serde, then fold the result into
/// `keybindings`/`ui` and return the parsed `[theme]` color overrides. The
/// file/section structure (and unknown-key rejection) is handled by serde via
/// [`RawConfig`]; the key-binding string grammar stays hand-rolled in
/// [`parse_key_binding`].
///
/// Pure aside from its `keybindings`/`ui` out-params: the global theme install
/// happens in [`KeyBindings::load`], so tests can assert on the returned
/// overrides without touching the process-wide `THEME_OVERRIDES` slot.
fn apply_config(
    keybindings: &mut KeyBindings,
    ui: &mut UiConfig,
    contents: &str,
) -> Result<UiThemeOverrides> {
    let raw: RawConfig = toml::from_str(contents).context("invalid config")?;

    *ui = UiConfig::from(raw.ui);

    let theme_overrides =
        UiThemeOverrides::try_from(raw.theme).context("invalid [theme] section")?;

    for (name, binding) in &raw.keybindings {
        let action =
            parse_action(name).with_context(|| format!("unknown keybinding action: {name}"))?;
        let bindings = binding
            .parse_bindings()
            .with_context(|| format!("invalid binding for {name}"))?;
        keybindings.set_action_bindings(action, bindings);
    }

    Ok(theme_overrides)
}

impl KeyBindings {
    /// Replace `action`'s bindings with `bindings`, stealing any of those keys
    /// away from other actions first so the last binding for a key wins.
    fn set_action_bindings(&mut self, action: Action, bindings: Vec<KeyBinding>) {
        for (existing_action, existing_bindings) in &mut self.bindings_by_action {
            if *existing_action != action {
                existing_bindings.retain(|existing_binding| !bindings.contains(existing_binding));
            }
        }

        self.bindings_by_action.insert(action, bindings);
    }
}

/// Sentinel string that unbinds an action's default keys: `next_file = "none"`.
const UNBIND_SENTINEL: &str = "none";

/// A `[keybindings]` value as it appears on disk: either a single key string
/// (`next_file = "l"`) or an array of key strings (`next_file = ["l", "tab"]`),
/// each binding the action to one key. The key-string grammar itself is still
/// parsed by [`parse_key_binding`].
///
/// An action is *unbound* (its default keys removed, mapping to nothing) by the
/// `"none"` sentinel string or an empty array `[]`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawBinding {
    One(String),
    Many(Vec<String>),
}

impl RawBinding {
    fn parse_bindings(&self) -> Result<Vec<KeyBinding>> {
        let keys: Vec<&str> = match self {
            // A lone "none" string unbinds the action.
            RawBinding::One(value) if value == UNBIND_SENTINEL => return Ok(Vec::new()),
            RawBinding::One(value) => vec![value.as_str()],
            // An empty array also unbinds the action.
            RawBinding::Many(values) => values.iter().map(String::as_str).collect(),
        };

        keys.iter().map(|key| parse_key_binding(key)).collect()
    }
}

fn parse_action(name: &str) -> Result<Action> {
    ACTIONS
        .iter()
        .find(|meta| meta.name == name)
        .map(|meta| meta.action)
        .ok_or_else(|| anyhow::anyhow!("{name}"))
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
    fn toml_comments_are_ignored() {
        let mut bindings = KeyBindings::default();
        let mut ui = UiConfig::default();
        apply_config(
            &mut bindings,
            &mut ui,
            r#"
            # whole-line comment
            [ui]
            tree = true # trailing comment
            [keybindings]
            page_down = "J" # rebind page down
            "#,
        )
        .expect("comments should be ignored");

        assert_eq!(ui.tree, Some(true));
        assert_eq!(
            bindings.action_for_key(key(KeyCode::Char('J'), KeyModifiers::SHIFT)),
            Some(Action::PageDown)
        );
    }

    #[test]
    fn unknown_section_is_rejected() {
        // deny_unknown_fields: a misspelled/unsupported [section] now errors
        // instead of being silently ignored.
        let error = apply_config(
            &mut KeyBindings::default(),
            &mut UiConfig::default(),
            r#"
            [keybinding]
            page_down = "J"
            "#,
        )
        .expect_err("unknown section should be rejected");

        assert!(
            error.to_string().contains("invalid config"),
            "error should mention the config: {error}"
        );
    }

    #[test]
    fn unknown_ui_key_is_rejected() {
        // A misspelled key inside a known section is also rejected.
        apply_config(
            &mut KeyBindings::default(),
            &mut UiConfig::default(),
            r#"
            [ui]
            treee = true
            "#,
        )
        .expect_err("unknown ui key should be rejected");
    }

    #[test]
    fn unbalanced_quote_is_rejected() {
        // toml's lexer rejects the unterminated string instead of accepting it.
        apply_config(
            &mut KeyBindings::default(),
            &mut UiConfig::default(),
            r#"
            [keybindings]
            page_down = "J
            "#,
        )
        .expect_err("unbalanced quote should be rejected");
    }

    #[test]
    fn unknown_keybinding_action_is_rejected() {
        let error = apply_config(
            &mut KeyBindings::default(),
            &mut UiConfig::default(),
            r#"
            [keybindings]
            nonexistent_action = "J"
            "#,
        )
        .expect_err("unknown action should be rejected");

        assert!(
            error.to_string().contains("unknown keybinding action"),
            "error should name the bad action: {error}"
        );
    }

    #[test]
    fn array_binds_multiple_keys_to_one_action() {
        let mut bindings = KeyBindings::default();
        apply_config(
            &mut bindings,
            &mut UiConfig::default(),
            r#"
            [keybindings]
            next_file = ["l", "right", "tab"]
            "#,
        )
        .expect("array binding should parse");

        for code in [KeyCode::Char('l'), KeyCode::Right, KeyCode::Tab] {
            assert_eq!(
                bindings.action_for_key(key(code, KeyModifiers::empty())),
                Some(Action::NextFile),
                "{code:?} should map to NextFile"
            );
        }
    }

    #[test]
    fn none_sentinel_unbinds_an_action() {
        let mut bindings = KeyBindings::default();
        // 'q' is the default Quit binding.
        assert_eq!(
            bindings.action_for_key(key(KeyCode::Char('q'), KeyModifiers::empty())),
            Some(Action::Quit)
        );

        apply_config(
            &mut bindings,
            &mut UiConfig::default(),
            r#"
            [keybindings]
            quit = "none"
            "#,
        )
        .expect("none sentinel should parse");

        assert_eq!(
            bindings.action_for_key(key(KeyCode::Char('q'), KeyModifiers::empty())),
            None,
            "quit should be unbound"
        );
        assert_eq!(
            bindings.action_for_key(key(KeyCode::Char('Q'), KeyModifiers::SHIFT)),
            None,
            "the secondary quit key should be unbound too"
        );
    }

    #[test]
    fn empty_array_unbinds_an_action() {
        let mut bindings = KeyBindings::default();
        apply_config(
            &mut bindings,
            &mut UiConfig::default(),
            r#"
            [keybindings]
            quit = []
            "#,
        )
        .expect("empty array should parse");

        assert_eq!(
            bindings.action_for_key(key(KeyCode::Char('q'), KeyModifiers::empty())),
            None,
            "empty array should unbind quit"
        );
    }

    #[test]
    fn array_binding_steals_keys_from_other_actions() {
        let mut bindings = KeyBindings::default();
        // 'j' defaults to ScrollDown; rebinding it (via an array) to PageDown
        // must remove it from ScrollDown.
        apply_config(
            &mut bindings,
            &mut UiConfig::default(),
            r#"
            [keybindings]
            page_down = ["j", "J"]
            "#,
        )
        .expect("array binding should parse");

        assert_eq!(
            bindings.action_for_key(key(KeyCode::Char('j'), KeyModifiers::empty())),
            Some(Action::PageDown)
        );
        // ScrollDown keeps its other default ('down') but loses 'j'.
        assert_eq!(
            bindings.action_for_key(key(KeyCode::Down, KeyModifiers::empty())),
            Some(Action::ScrollDown)
        );
    }

    /// Parse a config string and return only the `[theme]` overrides, asserting
    /// the rest of the parse succeeded. Avoids touching the process-global
    /// `THEME_OVERRIDES` slot (which `apply_config` never sets).
    fn theme_overrides_from(contents: &str) -> UiThemeOverrides {
        apply_config(
            &mut KeyBindings::default(),
            &mut UiConfig::default(),
            contents,
        )
        .expect("config should parse")
    }

    #[test]
    fn theme_section_overrides_specified_colors_only() {
        let overrides = theme_overrides_from(
            r##"
            [theme]
            accent = "#ff8800"
            diff_add_bg = "#102030"
            status_added = "green"
            "##,
        );

        // Specified colors are parsed (hex → Rgb, name → ANSI).
        assert_eq!(overrides.accent, Some(Color::Rgb(0xff, 0x88, 0x00)));
        assert_eq!(overrides.diff_add_bg, Some(Color::Rgb(0x10, 0x20, 0x30)));
        assert_eq!(overrides.status_added, Some(Color::Green));
        // Unspecified colors fall through (None → resolver keeps the default).
        assert_eq!(overrides.chrome, None);
        assert_eq!(overrides.diff_del_bg, None);
        assert!(!overrides.is_empty());
    }

    #[test]
    fn theme_section_accepts_three_digit_hex() {
        let overrides = theme_overrides_from(
            r##"
            [theme]
            accent = "#f0a"
            "##,
        );
        // #f0a expands to #ff00aa.
        assert_eq!(overrides.accent, Some(Color::Rgb(0xff, 0x00, 0xaa)));
    }

    #[test]
    fn absent_theme_section_yields_no_overrides() {
        let overrides = theme_overrides_from(
            r#"
            [ui]
            tree = true
            "#,
        );
        assert!(
            overrides.is_empty(),
            "no [theme] section should leave the env default unchanged"
        );
    }

    #[test]
    fn bad_theme_hex_is_rejected() {
        let error = apply_config(
            &mut KeyBindings::default(),
            &mut UiConfig::default(),
            r##"
            [theme]
            accent = "#zzzz"
            "##,
        )
        .expect_err("bad hex should be rejected");

        assert!(
            error.to_string().contains("[theme]"),
            "error should mention the theme section: {error}"
        );
    }

    #[test]
    fn unknown_theme_color_name_is_rejected() {
        apply_config(
            &mut KeyBindings::default(),
            &mut UiConfig::default(),
            r#"
            [theme]
            accent = "chartreuse"
            "#,
        )
        .expect_err("unknown color name should be rejected");
    }

    #[test]
    fn unknown_theme_key_is_rejected() {
        // deny_unknown_fields: a misspelled theme key is a hard error.
        apply_config(
            &mut KeyBindings::default(),
            &mut UiConfig::default(),
            r##"
            [theme]
            acent = "#ffffff"
            "##,
        )
        .expect_err("misspelled theme key should be rejected");
    }
}

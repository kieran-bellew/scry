//! Semantic UI theme.
//!
//! [`UiTheme`] is the single source of truth for every non-syntax color the TUI
//! draws: brand accent, secondary chrome, the selected-row highlight, the
//! file-status palette, search-match colors, the line-number gutter, and the
//! add/delete diff backgrounds. It supersedes the old scattering of fixed
//! `COLOR_*` constants and the standalone `DiffPalette`.
//!
//! Both a [`UiTheme::DARK`] and a [`UiTheme::LIGHT`] variant are provided, and
//! the active one is resolved exactly once via [`UI_THEME`] (a `LazyLock`) from
//! the same dark/light decision that picks the syntax theme. Downstream lanes
//! should read fields off [`ui_theme`] rather than reaching for raw colors.

use std::sync::LazyLock;

use ratatui::style::Color;

/// Add/delete background tints for diff rows. Luminance is balanced so `+` and
/// `-` rows read equally bright, and the `*_focused` variants brighten the
/// currently focused pane's rows. `*_emphasis` is the intra-line word-diff
/// background layered on top of the row tint.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DiffColors {
    pub(crate) del_bg: Color,
    pub(crate) add_bg: Color,
    pub(crate) del_bg_focused: Color,
    pub(crate) add_bg_focused: Color,
    pub(crate) del_emphasis: Color,
    pub(crate) add_emphasis: Color,
}

/// File-status palette: the colors keyed off a git status char (added,
/// deleted, renamed/copied, otherwise modified) and reused for the header
/// add/delete counters and the reviewed-state glyphs.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StatusColors {
    pub(crate) added: Color,
    pub(crate) deleted: Color,
    pub(crate) renamed: Color,
    pub(crate) modified: Color,
}

/// Search-match highlight: a high-visibility background with a contrasting
/// foreground, applied to every occurrence of the active query.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SearchColors {
    pub(crate) match_bg: Color,
    pub(crate) match_fg: Color,
}

/// The complete set of semantic UI colors for one terminal-background mode.
#[derive(Clone, Copy, Debug)]
pub(crate) struct UiTheme {
    /// scry's brand accent (teal): header brandmark + rule, watch indicator,
    /// footer keys. Distinct from the muted chrome color.
    pub(crate) accent: Color,
    /// Muted secondary chrome: rules, footer, fold markers, tree directories,
    /// overlay titles, and reviewed/dimmed text.
    pub(crate) chrome: Color,
    /// Background fill for the selected file-tree / commit-list row.
    pub(crate) selected_bg: Color,
    /// Reviewed-file accent (check marks, the "all reviewed" counter).
    pub(crate) reviewed: Color,
    /// Line-number gutter color.
    pub(crate) gutter: Color,
    pub(crate) status: StatusColors,
    pub(crate) search: SearchColors,
    pub(crate) diff: DiffColors,
}

impl UiTheme {
    pub(crate) const DARK: UiTheme = UiTheme {
        accent: Color::Rgb(78, 201, 176),
        chrome: Color::Rgb(130, 138, 156),
        selected_bg: Color::Rgb(40, 44, 56),
        reviewed: Color::Rgb(120, 180, 120),
        gutter: Color::Rgb(108, 114, 130),
        status: StatusColors {
            added: Color::Rgb(120, 180, 120),
            deleted: Color::Rgb(204, 110, 110),
            renamed: Color::Rgb(110, 150, 210),
            modified: Color::Rgb(212, 184, 92),
        },
        search: SearchColors {
            match_bg: Color::Rgb(190, 170, 70),
            match_fg: Color::Rgb(20, 20, 20),
        },
        diff: DiffColors {
            del_bg: Color::Rgb(58, 33, 38),
            add_bg: Color::Rgb(30, 48, 36),
            del_bg_focused: Color::Rgb(84, 42, 48),
            add_bg_focused: Color::Rgb(42, 68, 50),
            del_emphasis: Color::Rgb(122, 58, 64),
            add_emphasis: Color::Rgb(54, 98, 64),
        },
    };

    pub(crate) const LIGHT: UiTheme = UiTheme {
        // Teal accent, darkened from the dark variant so it stays legible on a
        // white background.
        accent: Color::Rgb(20, 130, 110),
        // Mid-grey chrome with enough contrast against white for the status bar
        // and rules to be readable (the old value washed out).
        chrome: Color::Rgb(96, 104, 122),
        // Soft blue-grey fill that visibly highlights the selected row while
        // leaving dark foreground text readable (the old dark-only tint made
        // selected rows unreadable on light terminals).
        selected_bg: Color::Rgb(210, 222, 238),
        reviewed: Color::Rgb(46, 132, 70),
        gutter: Color::Rgb(130, 138, 156),
        status: StatusColors {
            added: Color::Rgb(46, 132, 70),
            deleted: Color::Rgb(176, 56, 56),
            renamed: Color::Rgb(48, 96, 188),
            modified: Color::Rgb(150, 116, 20),
        },
        search: SearchColors {
            match_bg: Color::Rgb(250, 224, 120),
            match_fg: Color::Rgb(20, 20, 20),
        },
        diff: DiffColors {
            del_bg: Color::Rgb(255, 224, 224),
            add_bg: Color::Rgb(216, 244, 222),
            del_bg_focused: Color::Rgb(255, 203, 203),
            add_bg_focused: Color::Rgb(196, 236, 204),
            del_emphasis: Color::Rgb(250, 176, 176),
            add_emphasis: Color::Rgb(168, 220, 176),
        },
    };
}

/// The active UI theme, resolved once from the same dark/light decision that
/// selects the syntax theme.
static UI_THEME: LazyLock<UiTheme> = LazyLock::new(|| {
    if super::should_prefer_dark_theme() {
        UiTheme::DARK
    } else {
        UiTheme::LIGHT
    }
});

/// Accessor for the resolved [`UiTheme`].
pub(crate) fn ui_theme() -> &'static UiTheme {
    &UI_THEME
}

//! Semantic UI theme.
//!
//! [`UiTheme`] is the single source of truth for every non-syntax color the TUI
//! draws: brand accent, secondary chrome, the selected-row highlight, the
//! file-status palette, search-match colors, the line-number gutter, and the
//! add/delete diff backgrounds. It supersedes the old scattering of fixed
//! `COLOR_*` constants and the standalone `DiffPalette`.
//!
//! Both a [`UiTheme::DARK`] and a [`UiTheme::LIGHT`] variant are provided, each
//! with a colorblind-safe (blue/orange) sibling, and the active one is resolved
//! exactly once via [`UI_THEME`] (a `LazyLock`) from the same dark/light
//! decision that picks the syntax theme, the colorblind preference, and the
//! [`ColorMode`] (truecolor / 256-color / no-color). Downstream lanes should
//! read fields off [`ui_theme`] rather than reaching for raw colors, and route
//! every other color (e.g. syntax foregrounds) through [`adjust_color`] so the
//! `NO_COLOR` and 256-color fallbacks apply uniformly.

use std::sync::LazyLock;

use ratatui::style::Color;

/// How resolved colors are emitted, chosen once from the environment.
///
/// - [`ColorMode::TrueColor`] passes 24-bit `Color::Rgb` through unchanged.
/// - [`ColorMode::Ansi256`] quantizes every `Color::Rgb` to the nearest entry
///   of the xterm-256 palette for terminals that lack 24-bit color.
/// - [`ColorMode::NoColor`] drops all styling colors to `Color::Reset`,
///   honoring the `NO_COLOR` convention (<https://no-color.org>).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ColorMode {
    TrueColor,
    Ansi256,
    NoColor,
}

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

    /// Deuteranopia/protanopia-safe dark variant: the diff add/delete axis is
    /// recolored from red/green to orange (deletions) / blue (additions), which
    /// stays distinguishable under the common red-green color-vision
    /// deficiencies. The status palette is shifted onto the same blue/orange
    /// axis so the file tree and headers stay consistent with the diff.
    pub(crate) const DARK_COLORBLIND: UiTheme = UiTheme {
        accent: Color::Rgb(86, 180, 233),
        chrome: Color::Rgb(130, 138, 156),
        selected_bg: Color::Rgb(40, 44, 56),
        reviewed: Color::Rgb(86, 180, 233),
        gutter: Color::Rgb(108, 114, 130),
        status: StatusColors {
            added: Color::Rgb(86, 180, 233),
            deleted: Color::Rgb(230, 159, 0),
            renamed: Color::Rgb(150, 120, 210),
            modified: Color::Rgb(212, 184, 92),
        },
        search: SearchColors {
            match_bg: Color::Rgb(190, 170, 70),
            match_fg: Color::Rgb(20, 20, 20),
        },
        diff: DiffColors {
            del_bg: Color::Rgb(58, 44, 22),
            add_bg: Color::Rgb(24, 42, 60),
            del_bg_focused: Color::Rgb(86, 64, 28),
            add_bg_focused: Color::Rgb(34, 60, 86),
            del_emphasis: Color::Rgb(122, 88, 30),
            add_emphasis: Color::Rgb(46, 84, 122),
        },
    };

    /// Deuteranopia/protanopia-safe light variant. Same blue/orange axis as
    /// [`UiTheme::DARK_COLORBLIND`], darkened for legibility on white.
    pub(crate) const LIGHT_COLORBLIND: UiTheme = UiTheme {
        accent: Color::Rgb(0, 92, 160),
        chrome: Color::Rgb(96, 104, 122),
        selected_bg: Color::Rgb(210, 222, 238),
        reviewed: Color::Rgb(0, 92, 160),
        gutter: Color::Rgb(130, 138, 156),
        status: StatusColors {
            added: Color::Rgb(0, 92, 160),
            deleted: Color::Rgb(176, 110, 0),
            renamed: Color::Rgb(110, 80, 170),
            modified: Color::Rgb(150, 116, 20),
        },
        search: SearchColors {
            match_bg: Color::Rgb(250, 224, 120),
            match_fg: Color::Rgb(20, 20, 20),
        },
        diff: DiffColors {
            del_bg: Color::Rgb(252, 238, 214),
            add_bg: Color::Rgb(218, 234, 250),
            del_bg_focused: Color::Rgb(250, 226, 184),
            add_bg_focused: Color::Rgb(196, 222, 248),
            del_emphasis: Color::Rgb(244, 206, 150),
            add_emphasis: Color::Rgb(168, 204, 244),
        },
    };
}

/// True when a colorblind-safe palette is requested. Driven by the `SCRY_COLORBLIND`
/// env var (any value other than empty / `0` / `false` / `off` / `no` enables it).
fn prefer_colorblind_palette() -> bool {
    match std::env::var("SCRY_COLORBLIND") {
        Ok(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "off" | "no"
        ),
        Err(_) => false,
    }
}

/// Resolve the [`ColorMode`] from the environment, honoring `NO_COLOR` first
/// (its mere presence — even empty — disables color per the convention), then
/// an explicit `SCRY_COLOR=256` / `SCRY_COLOR=truecolor` override, then a
/// truecolor probe via `COLORTERM` (`truecolor` / `24bit`). Terminals that do
/// not advertise truecolor fall back to the quantized 256-color palette.
fn resolve_color_mode() -> ColorMode {
    if std::env::var_os("NO_COLOR").is_some() {
        return ColorMode::NoColor;
    }
    if let Ok(value) = std::env::var("SCRY_COLOR") {
        match value.trim().to_ascii_lowercase().as_str() {
            "none" | "no" | "off" | "0" => return ColorMode::NoColor,
            "256" | "ansi256" | "8bit" => return ColorMode::Ansi256,
            "truecolor" | "24bit" | "rgb" => return ColorMode::TrueColor,
            _ => {}
        }
    }
    match std::env::var("COLORTERM") {
        Ok(value)
            if matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "truecolor" | "24bit"
            ) =>
        {
            ColorMode::TrueColor
        }
        // No truecolor signal: assume a 256-color terminal and quantize.
        _ => ColorMode::Ansi256,
    }
}

/// The active color emission mode, resolved once.
static COLOR_MODE: LazyLock<ColorMode> = LazyLock::new(resolve_color_mode);

/// Accessor for the resolved [`ColorMode`].
pub(crate) fn color_mode() -> ColorMode {
    *COLOR_MODE
}

/// Map one channel byte to its index on the 6-level (0,95,135,175,215,255) xterm
/// color cube axis.
fn cube_index(value: u8) -> u8 {
    // Cube levels: 0, 95, 135, 175, 215, 255. Pick the nearest.
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let mut best = 0u8;
    let mut best_dist = u16::MAX;
    for (index, level) in LEVELS.iter().enumerate() {
        let dist = (value as i16 - *level as i16).unsigned_abs();
        if dist < best_dist {
            best_dist = dist;
            best = index as u8;
        }
    }
    best
}

fn cube_level(index: u8) -> i32 {
    const LEVELS: [i32; 6] = [0, 95, 135, 175, 215, 255];
    LEVELS[index as usize]
}

/// Quantize a 24-bit RGB color to the nearest xterm-256 palette index, choosing
/// between the 6x6x6 color cube (indexes 16-231) and the 24-step grayscale ramp
/// (232-255), whichever is closer to the requested color.
fn quantize_to_256(r: u8, g: u8, b: u8) -> u8 {
    // Candidate from the 6x6x6 color cube.
    let (cr, cg, cb) = (cube_index(r), cube_index(g), cube_index(b));
    let cube_code = 16 + 36 * cr + 6 * cg + cb;
    let cube_dist = {
        let dr = r as i32 - cube_level(cr);
        let dg = g as i32 - cube_level(cg);
        let db = b as i32 - cube_level(cb);
        dr * dr + dg * dg + db * db
    };

    // Candidate from the 24-step grayscale ramp (codes 232..=255 → 8..=238).
    let gray = (r as u32 + g as u32 + b as u32) / 3;
    let gray_step = if gray < 8 {
        0
    } else {
        ((gray - 8) / 10).min(23)
    } as u8;
    let gray_value = 8 + 10 * gray_step as i32;
    let gray_code = 232 + gray_step;
    let gray_dist = {
        let dr = r as i32 - gray_value;
        let dg = g as i32 - gray_value;
        let db = b as i32 - gray_value;
        dr * dr + dg * dg + db * db
    };

    if gray_dist < cube_dist {
        gray_code
    } else {
        cube_code
    }
}

/// Apply the active [`ColorMode`] to a single color. `NO_COLOR` drops it to the
/// terminal default; 256-color mode quantizes truecolor `Rgb` values; truecolor
/// mode is a no-op. Non-`Rgb` colors (already-indexed / named) pass through
/// except under `NO_COLOR`.
pub(crate) fn adjust_color(color: Color) -> Color {
    match color_mode() {
        ColorMode::TrueColor => color,
        ColorMode::NoColor => Color::Reset,
        ColorMode::Ansi256 => match color {
            Color::Rgb(r, g, b) => Color::Indexed(quantize_to_256(r, g, b)),
            other => other,
        },
    }
}

impl UiTheme {
    /// Return a copy of this theme with every color routed through
    /// [`adjust_color`], so the resolved theme already reflects the active
    /// `NO_COLOR` / 256-color fallback and downstream code reads final colors.
    fn adjusted(self) -> UiTheme {
        UiTheme {
            accent: adjust_color(self.accent),
            chrome: adjust_color(self.chrome),
            selected_bg: adjust_color(self.selected_bg),
            reviewed: adjust_color(self.reviewed),
            gutter: adjust_color(self.gutter),
            status: StatusColors {
                added: adjust_color(self.status.added),
                deleted: adjust_color(self.status.deleted),
                renamed: adjust_color(self.status.renamed),
                modified: adjust_color(self.status.modified),
            },
            search: SearchColors {
                match_bg: adjust_color(self.search.match_bg),
                match_fg: adjust_color(self.search.match_fg),
            },
            diff: DiffColors {
                del_bg: adjust_color(self.diff.del_bg),
                add_bg: adjust_color(self.diff.add_bg),
                del_bg_focused: adjust_color(self.diff.del_bg_focused),
                add_bg_focused: adjust_color(self.diff.add_bg_focused),
                del_emphasis: adjust_color(self.diff.del_emphasis),
                add_emphasis: adjust_color(self.diff.add_emphasis),
            },
        }
    }
}

/// The env-resolved base theme — the dark/light/colorblind constant the
/// environment selects, *before* any config `[theme]` overrides or the
/// `ColorMode` adjustment. Config `[theme]` overrides merge onto this in the
/// [`UI_THEME`] resolver; absent a config it is adjusted directly so the
/// env-only default keeps working unchanged.
fn resolved_base_theme() -> UiTheme {
    let dark = super::should_prefer_dark_theme();
    let colorblind = prefer_colorblind_palette();
    match (dark, colorblind) {
        (true, false) => UiTheme::DARK,
        (false, false) => UiTheme::LIGHT,
        (true, true) => UiTheme::DARK_COLORBLIND,
        (false, true) => UiTheme::LIGHT_COLORBLIND,
    }
}

/// A set of optional per-field color overrides for the resolved [`UiTheme`].
///
/// Every field is `Option`: a `Some` replaces that semantic color, a `None`
/// falls through to the env-resolved dark/light default. The owning type and
/// its `[theme]`-section parser live in [`crate::config`]; the resolver here
/// merges them onto the env base. (Defined in `config.rs` because the private
/// `render::theme` module is not reachable from the top-level `config` module,
/// whereas `config` *is* reachable from here — so the override data flows
/// `config` → `theme`.)
pub(crate) use crate::config::UiThemeOverrides;

impl UiTheme {
    /// Return a copy of this theme with each `Some` override applied. Colors are
    /// taken verbatim (raw truecolor); the caller is expected to run the result
    /// through [`UiTheme::adjusted`] so the active `ColorMode` fallback applies.
    fn with_overrides(self, overrides: &UiThemeOverrides) -> UiTheme {
        UiTheme {
            accent: overrides.accent.unwrap_or(self.accent),
            chrome: overrides.chrome.unwrap_or(self.chrome),
            selected_bg: overrides.selected_bg.unwrap_or(self.selected_bg),
            reviewed: overrides.reviewed.unwrap_or(self.reviewed),
            gutter: overrides.gutter.unwrap_or(self.gutter),
            status: StatusColors {
                added: overrides.status_added.unwrap_or(self.status.added),
                deleted: overrides.status_deleted.unwrap_or(self.status.deleted),
                renamed: overrides.status_renamed.unwrap_or(self.status.renamed),
                modified: overrides.status_modified.unwrap_or(self.status.modified),
            },
            search: SearchColors {
                match_bg: overrides.search_match_bg.unwrap_or(self.search.match_bg),
                match_fg: overrides.search_match_fg.unwrap_or(self.search.match_fg),
            },
            diff: DiffColors {
                del_bg: overrides.diff_del_bg.unwrap_or(self.diff.del_bg),
                add_bg: overrides.diff_add_bg.unwrap_or(self.diff.add_bg),
                del_bg_focused: overrides
                    .diff_del_bg_focused
                    .unwrap_or(self.diff.del_bg_focused),
                add_bg_focused: overrides
                    .diff_add_bg_focused
                    .unwrap_or(self.diff.add_bg_focused),
                del_emphasis: overrides
                    .diff_del_emphasis
                    .unwrap_or(self.diff.del_emphasis),
                add_emphasis: overrides
                    .diff_add_emphasis
                    .unwrap_or(self.diff.add_emphasis),
            },
        }
    }
}

/// The active UI theme, resolved once: the env-selected base, with any
/// config `[theme]` overrides ([`crate::config::configured_theme_overrides`])
/// merged in, then color-mode-adjusted.
///
/// Override path: `config.rs` parses `[theme]` during `KeyBindings::load`
/// (already wired into `lib::run`) and stores a [`UiThemeOverrides`] in a
/// crate-level `OnceLock`. This `LazyLock` is resolved lazily on the first
/// [`ui_theme`] read — which happens at first render, after config load — so
/// the overrides are visible by then. Absent a `[theme]` section the
/// accessor returns `None` and the env-only base is used unchanged.
static UI_THEME: LazyLock<UiTheme> = LazyLock::new(|| {
    let base = resolved_base_theme();
    match crate::config::configured_theme_overrides() {
        Some(overrides) => base.with_overrides(overrides),
        None => base,
    }
    .adjusted()
});

/// Accessor for the resolved [`UiTheme`].
pub(crate) fn ui_theme() -> &'static UiTheme {
    &UI_THEME
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_overrides_replaces_only_specified_fields() {
        let base = UiTheme::DARK;
        let overrides = UiThemeOverrides {
            accent: Some(Color::Rgb(1, 2, 3)),
            diff_add_bg: Some(Color::Rgb(4, 5, 6)),
            status_added: Some(Color::Green),
            ..UiThemeOverrides::default()
        };

        let merged = base.with_overrides(&overrides);

        // Overridden fields take the new value.
        assert_eq!(merged.accent, Color::Rgb(1, 2, 3));
        assert_eq!(merged.diff.add_bg, Color::Rgb(4, 5, 6));
        assert_eq!(merged.status.added, Color::Green);
        // Everything else is untouched from the base.
        assert_eq!(merged.chrome, base.chrome);
        assert_eq!(merged.diff.del_bg, base.diff.del_bg);
        assert_eq!(merged.status.deleted, base.status.deleted);
    }

    #[test]
    fn empty_overrides_leave_the_base_unchanged() {
        let base = UiTheme::LIGHT;
        let merged = base.with_overrides(&UiThemeOverrides::default());
        assert_eq!(merged.accent, base.accent);
        assert_eq!(merged.chrome, base.chrome);
        assert_eq!(merged.diff.add_bg, base.diff.add_bg);
    }

    #[test]
    fn quantize_maps_pure_colors_into_the_256_palette_range() {
        // Pure white and black land on valid xterm-256 indices.
        assert!(matches!(
            adjust_color_in(Color::Rgb(255, 255, 255), ColorMode::Ansi256),
            Color::Indexed(_)
        ));
        assert!(matches!(
            adjust_color_in(Color::Rgb(0, 0, 0), ColorMode::Ansi256),
            Color::Indexed(_)
        ));
    }

    #[test]
    fn quantize_picks_grayscale_ramp_for_neutral_colors() {
        // A mid grey is closer to the grayscale ramp (232..=255) than the cube.
        let Color::Indexed(code) = quantize(128, 128, 128) else {
            panic!("expected indexed");
        };
        assert!(
            (232..=255).contains(&code),
            "expected grayscale ramp, got {code}"
        );
    }

    #[test]
    fn no_color_mode_drops_every_color_to_reset() {
        assert_eq!(
            adjust_color_in(Color::Rgb(78, 201, 176), ColorMode::NoColor),
            Color::Reset
        );
        assert_eq!(
            adjust_color_in(Color::Indexed(42), ColorMode::NoColor),
            Color::Reset
        );
    }

    #[test]
    fn truecolor_mode_is_a_passthrough() {
        let c = Color::Rgb(1, 2, 3);
        assert_eq!(adjust_color_in(c, ColorMode::TrueColor), c);
    }

    // Test helpers that exercise the pure transforms without depending on the
    // process-global resolved ColorMode.
    fn quantize(r: u8, g: u8, b: u8) -> Color {
        Color::Indexed(quantize_to_256(r, g, b))
    }
    fn adjust_color_in(color: Color, mode: ColorMode) -> Color {
        match mode {
            ColorMode::TrueColor => color,
            ColorMode::NoColor => Color::Reset,
            ColorMode::Ansi256 => match color {
                Color::Rgb(r, g, b) => Color::Indexed(quantize_to_256(r, g, b)),
                other => other,
            },
        }
    }
}

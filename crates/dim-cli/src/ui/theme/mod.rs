pub mod ansi;
pub mod contrast;
pub mod detect;
pub mod palette;
pub mod themes;

use contrast::{
    COLORED_TEXT, Floor, NON_TEXT, TEXT, lift_to_contrast, parse_hex, surface_for_background,
    to_hex,
};
pub use palette::{Appearance, CodePalette, ColorMode, Palette};

#[derive(Debug, Clone)]
pub struct Theme {
    pub mode: ColorMode,
    pub appearance: Appearance,
    pub palette: Palette,
    pub code: CodePalette,
}

impl Theme {
    pub fn system(mode: ColorMode, appearance: Appearance, background: Option<&str>) -> Self {
        let mut palette = palette::terminal_palette(mode, appearance);
        let mut code = palette::terminal_code_palette(mode, appearance);
        let bg = background
            .and_then(parse_hex)
            .unwrap_or_else(|| palette::default_background(appearance));
        if palette::light_ramp_applies(mode, appearance) {
            palette = with_floors(palette, bg);
            code = with_code_floor(code, bg);
        }
        (palette.scroll_thumb, palette.scroll_track) = palette::scrollbar_specs(mode, bg);
        Self {
            mode,
            appearance,
            palette,
            code,
        }
    }

    pub fn named(
        id: &str,
        mode: ColorMode,
        appearance: Appearance,
        background: Option<&str>,
    ) -> Self {
        let Some(entry) = themes::THEMES.iter().find(|t| t.id == id) else {
            return Self::system(mode, appearance, background);
        };
        let usable = matches!(mode, ColorMode::TrueColor | ColorMode::Ansi256)
            && entry.dark == matches!(appearance, Appearance::Dark);
        if !usable {
            return Self::system(mode, appearance, background);
        }
        let bg = background
            .and_then(parse_hex)
            .or_else(|| parse_hex(entry.background));
        let terminal = palette::terminal_palette(mode, appearance);
        let (scroll_thumb, scroll_track) = palette::scrollbar_specs(
            mode,
            bg.unwrap_or_else(|| palette::default_background(appearance)),
        );
        let own = |h: &str| h.to_owned();
        let mut palette = Palette {
            accent: own(entry.accent),
            on_accent: own(entry.background),
            user: own(entry.accent),
            keybind: own(entry.func),
            activity: terminal.activity,
            text: own(entry.text),
            text_soft: own(entry.text_soft),
            muted: own(entry.muted),
            faint: own(entry.faint),
            success: own(entry.success),
            warning: own(entry.warning),
            danger: own(entry.danger),
            permission_read: terminal.permission_read,
            permission_write: terminal.permission_write,
            permission_full: terminal.permission_full,
            diff_add: terminal.diff_add,
            diff_remove: terminal.diff_remove,
            tool_hover: terminal.tool_hover,
            highlight: own(entry.highlight),
            border: own(entry.border),
            surface: entry.surface.map(own),
            scroll_thumb,
            scroll_track,
        };
        let mut code = CodePalette {
            keyword: own(entry.keyword),
            string: own(entry.string),
            number: own(entry.number),
            comment: own(entry.comment),
            func: own(entry.func),
            type_: own(entry.type_),
            constant: own(entry.constant),
            operator: own(entry.operator),
            punctuation: own(entry.punctuation),
        };
        if let Some(bg) = bg {
            palette = with_floors(palette, bg);
            code = with_code_floor(code, bg);
        }
        Self {
            mode,
            appearance,
            palette,
            code,
        }
    }

    pub fn detect(env: &detect::Env, is_tty: bool, osc11: Option<&str>) -> (&'static str, Self) {
        let mode = detect::color_mode(env, is_tty);
        let (appearance, background) = detect::resolve_appearance(env, osc11);
        let apple_terminal = env
            .get("TERM_PROGRAM")
            .is_some_and(|v| v == "Apple_Terminal")
            || env.get("TERM").is_some_and(|v| v.starts_with("nsterm"));
        let unknown_apple_background = apple_terminal
            && background.is_none()
            && detect::appearance_from_override(env).is_none()
            && detect::appearance_from_colorfgbg(env).is_none();
        let id = if matches!(mode, ColorMode::TrueColor | ColorMode::Ansi256)
            && appearance == Appearance::Dark
            && !unknown_apple_background
        {
            "dim-dark"
        } else {
            "system"
        };
        (id, Self::named(id, mode, appearance, background.as_deref()))
    }
}

fn lift(
    hex: &str,
    background: contrast::Rgb,
    surface: Option<contrast::Rgb>,
    floor: Floor,
) -> String {
    let Some(color) = parse_hex(hex) else {
        return hex.to_owned();
    };
    let on_background = lift_to_contrast(color, background, floor);
    let result = match surface {
        Some(surface) => lift_to_contrast(on_background, surface, floor),
        None => on_background,
    };
    to_hex(result)
}

fn with_floors(palette: Palette, background: contrast::Rgb) -> Palette {
    let surface = palette
        .surface
        .as_deref()
        .and_then(parse_hex)
        .map(|s| surface_for_background(s, background));
    let lift_text = |hex: &str, floor| lift(hex, background, surface, floor);
    let lift_bg = |hex: &str, floor| lift(hex, background, None, floor);
    Palette {
        accent: lift_text(&palette.accent, COLORED_TEXT),
        on_accent: palette.on_accent,
        user: lift_text(&palette.user, COLORED_TEXT),
        keybind: lift_text(&palette.keybind, COLORED_TEXT),
        activity: lift_text(&palette.activity, COLORED_TEXT),
        text: lift_text(&palette.text, TEXT),
        text_soft: lift_text(&palette.text_soft, TEXT),
        muted: lift_text(&palette.muted, TEXT),
        faint: lift_bg(&palette.faint, NON_TEXT),
        success: lift_text(&palette.success, COLORED_TEXT),
        warning: lift_text(&palette.warning, COLORED_TEXT),
        danger: lift_text(&palette.danger, COLORED_TEXT),
        permission_read: lift_text(&palette.permission_read, COLORED_TEXT),
        permission_write: lift_text(&palette.permission_write, COLORED_TEXT),
        permission_full: lift_text(&palette.permission_full, COLORED_TEXT),
        diff_add: palette.diff_add,
        diff_remove: palette.diff_remove,
        tool_hover: palette.tool_hover,
        highlight: lift_text(&palette.highlight, COLORED_TEXT),
        border: lift_bg(&palette.border, NON_TEXT),
        surface: surface.map(to_hex).or(palette.surface),
        scroll_thumb: palette.scroll_thumb,
        scroll_track: palette.scroll_track,
    }
}

fn with_code_floor(code: CodePalette, background: contrast::Rgb) -> CodePalette {
    let l = |hex: &str| lift(hex, background, None, COLORED_TEXT);
    CodePalette {
        keyword: l(&code.keyword),
        string: l(&code.string),
        number: l(&code.number),
        comment: l(&code.comment),
        func: l(&code.func),
        type_: l(&code.type_),
        constant: l(&code.constant),
        operator: l(&code.operator),
        punctuation: l(&code.punctuation),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_system_theme_is_the_terminals_own_colours() {
        for mode in [ColorMode::TrueColor, ColorMode::Ansi256, ColorMode::Ansi16] {
            let theme = Theme::system(mode, Appearance::Dark, None);
            assert_eq!(theme.palette.accent, "ansi:3");
            assert_eq!(theme.palette.text, "default");
            assert_eq!(theme.palette.muted, "dim");
            assert_eq!(theme.palette.surface, None);
        }
    }

    #[test]
    fn a_light_terminal_takes_the_hex_ramp_for_its_colours() {
        let theme = Theme::system(ColorMode::TrueColor, Appearance::Light, Some("#ffffff"));
        let white = parse_hex("#ffffff").unwrap();
        for role in [
            &theme.palette.accent,
            &theme.palette.highlight,
            &theme.palette.keybind,
            &theme.palette.activity,
            &theme.palette.permission_read,
            &theme.palette.permission_write,
            &theme.palette.permission_full,
            &theme.code.number,
        ] {
            let color = parse_hex(role).expect("hex role on a light terminal");
            assert!(contrast::contrast_ratio(color, white) >= 4.5, "{role}");
        }
        assert_eq!(theme.palette.text, "default");
        assert!(contrast::contrast_ratio(parse_hex(&theme.palette.muted).unwrap(), white) >= 4.5);
        assert_eq!(theme.palette.on_accent, "#ffffff");
        let few = Theme::system(ColorMode::Ansi16, Appearance::Light, None);
        assert_eq!(few.palette.accent, "ansi:3");
        assert_eq!(few.palette.activity, "ansi:12");
        assert_eq!(few.palette.permission_read, "ansi:6");
        assert_eq!(few.palette.permission_write, "ansi:5");
        assert_eq!(few.palette.permission_full, "ansi:3");
        for mode in [ColorMode::TrueColor, ColorMode::Ansi256] {
            for id in ["system", "dim-light", "monokai-light"] {
                for background in ["#ffffff", "#f5f5f5", "#d0d0d0"] {
                    let theme = Theme::named(id, mode, Appearance::Light, Some(background));
                    let blue = parse_hex(&theme.palette.activity).unwrap();
                    let background = parse_hex(background).unwrap();
                    assert!(contrast::contrast_ratio(blue, background) >= COLORED_TEXT.ratio);
                    assert!(contrast::apca_lightness_contrast(blue, background) >= COLORED_TEXT.lc);
                    assert!(
                        blue[2] > blue[1] && blue[1] > blue[0],
                        "activity stays blue"
                    );
                }
            }
        }
    }

    #[test]
    fn dark_palette_on_a_white_background_is_lifted_to_stay_readable() {
        let theme = Theme::named(
            "monokai-dark",
            ColorMode::TrueColor,
            Appearance::Dark,
            Some("#ffffff"),
        );
        let white = parse_hex("#ffffff").unwrap();
        let accent = parse_hex(&theme.palette.accent).unwrap();
        assert!(contrast::contrast_ratio(accent, white) >= 4.5);
        let activity = parse_hex(&theme.palette.activity).unwrap();
        assert!(contrast::contrast_ratio(activity, white) >= COLORED_TEXT.ratio);
    }

    #[test]
    fn scrollbar_colors_derive_rgb_for_truecolor_and_fall_back_for_lower_color_modes() {
        let track_min = contrast::SCROLLBAR_TRACK_MIN_CONTRAST;
        let thumb_min = contrast::SCROLLBAR_THUMB_MIN_CONTRAST;
        let thumb_track_min = contrast::SCROLLBAR_THUMB_TRACK_MIN_CONTRAST;

        for (appearance, backgrounds, ids) in [
            (
                Appearance::Light,
                ["#ffffff", "#f5f5f5", "#fdf6e3", "#d0d0d0", "#767676"],
                ["system", "dim-light", "monokai-light"],
            ),
            (
                Appearance::Dark,
                ["#000000", "#0a0a0a", "#1e1e1e", "#002b36", "#757575"],
                ["system", "dim-dark", "monokai-dark"],
            ),
        ] {
            for bg_hex in backgrounds {
                let bg = parse_hex(bg_hex).unwrap();
                for id in ids {
                    let theme = Theme::named(id, ColorMode::TrueColor, appearance, Some(bg_hex));
                    let thumb_spec = ansi::spec(&theme.palette.scroll_thumb);
                    let track_spec = ansi::spec(&theme.palette.scroll_track);
                    assert!(
                        matches!(thumb_spec, Some(ansi::Spec::Rgb(..))),
                        "{id} {appearance:?} {bg_hex}: thumb={}",
                        theme.palette.scroll_thumb
                    );
                    assert!(
                        matches!(track_spec, Some(ansi::Spec::Rgb(..))),
                        "{id} {appearance:?} {bg_hex}: track={}",
                        theme.palette.scroll_track
                    );
                    let thumb = parse_hex(&theme.palette.scroll_thumb).unwrap();
                    let track = parse_hex(&theme.palette.scroll_track).unwrap();
                    assert!(
                        contrast::contrast_ratio(track, bg) >= track_min,
                        "{id} {appearance:?} {bg_hex}: track={}",
                        theme.palette.scroll_track
                    );
                    assert!(
                        contrast::contrast_ratio(thumb, bg) >= thumb_min,
                        "{id} {appearance:?} {bg_hex}: thumb={}",
                        theme.palette.scroll_thumb
                    );
                    assert!(
                        contrast::contrast_ratio(thumb, track) >= thumb_track_min,
                        "{id} {appearance:?} {bg_hex}: thumb={} track={}",
                        theme.palette.scroll_thumb,
                        theme.palette.scroll_track
                    );
                }
            }
        }

        let white = Theme::system(ColorMode::TrueColor, Appearance::Light, Some("#ffffff"));
        let cream = Theme::system(ColorMode::TrueColor, Appearance::Light, Some("#fdf6e3"));
        assert_ne!(white.palette.scroll_track, cream.palette.scroll_track);
        let near_black = Theme::named(
            "dim-dark",
            ColorMode::TrueColor,
            Appearance::Dark,
            Some("#0a0a0a"),
        );
        let charcoal = Theme::named(
            "dim-dark",
            ColorMode::TrueColor,
            Appearance::Dark,
            Some("#1e1e1e"),
        );
        assert_ne!(
            near_black.palette.scroll_track,
            charcoal.palette.scroll_track
        );

        for (id, appearance, expected_bg) in [
            ("system", Appearance::Light, "#f5f5f5"),
            ("system", Appearance::Dark, "#0a0a0a"),
        ] {
            let theme = Theme::named(id, ColorMode::TrueColor, appearance, None);
            let bg = parse_hex(expected_bg).unwrap();
            let thumb = parse_hex(&theme.palette.scroll_thumb).expect("rgb thumb");
            let track = parse_hex(&theme.palette.scroll_track).expect("rgb track");
            assert!(contrast::contrast_ratio(track, bg) >= track_min);
            assert!(contrast::contrast_ratio(thumb, bg) >= thumb_min);
            assert!(contrast::contrast_ratio(thumb, track) >= thumb_track_min);
        }
        for entry in themes::THEMES {
            let appearance = if entry.dark {
                Appearance::Dark
            } else {
                Appearance::Light
            };
            let theme = Theme::named(entry.id, ColorMode::TrueColor, appearance, None);
            let bg = parse_hex(entry.background).unwrap();
            let thumb = parse_hex(&theme.palette.scroll_thumb).expect("rgb thumb");
            let track = parse_hex(&theme.palette.scroll_track).expect("rgb track");
            assert!(contrast::contrast_ratio(track, bg) >= track_min);
            assert!(contrast::contrast_ratio(thumb, bg) >= thumb_min);
            assert!(contrast::contrast_ratio(thumb, track) >= thumb_track_min);
        }

        let mut env = detect::Env::new();
        env.insert("COLORTERM".into(), "truecolor".into());
        let (id, light) = Theme::detect(&env, true, Some("#ffffff"));
        assert_eq!(id, "system");
        assert!(matches!(
            ansi::spec(&light.palette.scroll_track),
            Some(ansi::Spec::Rgb(..))
        ));
        let (id, dark) = Theme::detect(&env, true, Some("#1e1e1e"));
        assert_eq!(id, "dim-dark");
        assert!(matches!(
            ansi::spec(&dark.palette.scroll_thumb),
            Some(ansi::Spec::Rgb(..))
        ));

        for mode in [ColorMode::Ansi256, ColorMode::Ansi16] {
            for (appearance, bg, ids) in [
                (
                    Appearance::Light,
                    Some("#ffffff"),
                    ["system", "dim-light", "monokai-light"],
                ),
                (
                    Appearance::Dark,
                    Some("#1e1e1e"),
                    ["system", "dim-dark", "monokai-dark"],
                ),
            ] {
                let raw = palette::terminal_palette(mode, appearance);
                assert_eq!(raw.scroll_track, "dim");
                assert_eq!(raw.scroll_thumb, "default");
                for id in ids {
                    for background in [None, bg] {
                        let theme = Theme::named(id, mode, appearance, background);
                        assert_eq!(
                            theme.palette.scroll_track, "dim",
                            "{id} {mode:?} {appearance:?} {background:?}"
                        );
                        assert_eq!(
                            theme.palette.scroll_thumb, "default",
                            "{id} {mode:?} {appearance:?} {background:?}"
                        );
                    }
                }
            }
        }
    }
}

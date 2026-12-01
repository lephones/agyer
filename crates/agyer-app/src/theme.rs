use agyer_core::config::{AppConfig, ThemeMode};
use gpui::{rgb, rgba, App, Hsla, SharedString, Window, WindowAppearance};

/// GitHub Alert visual categories used across Markdown previews and inline banners.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertTone {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
}

/// Foreground / background / accent-border triple for banners and GitHub Alerts.
#[derive(Debug, Clone, Copy)]
pub struct AlertColors {
    pub fg: Hsla,
    pub bg: Hsla,
    pub border: Hsla,
}

/// Semantic color palette for `agyer` supporting macOS Dark and Light appearances (GEMINI.md §3.1).
///
/// NOTE: All original M0 public fields are kept intact so `ui-terminal` and `ui-viewers`
/// remain 100% source-compatible across parallel modules.
#[derive(Debug, Clone, Copy)]
pub struct ThemePalette {
    pub is_dark: bool,
    pub window_bg: Hsla,
    pub sidebar_bg: Hsla,
    pub sidebar_secondary_bg: Hsla,
    pub surface_bg: Hsla,
    pub surface_hover_bg: Hsla,
    pub surface_active_bg: Hsla,
    pub border: Hsla,
    pub border_subtle: Hsla,
    pub resize_handle_hover: Hsla,
    pub text_primary: Hsla,
    pub text_secondary: Hsla,
    pub text_muted: Hsla,
    pub accent: Hsla,
    pub accent_soft_bg: Hsla,
    pub status_connected: Hsla,
    pub status_connecting: Hsla,
    pub status_disconnected: Hsla,
    pub warning_bg: Hsla,
    pub warning_fg: Hsla,
    pub danger_fg: Hsla,
    pub terminal_bg: Hsla,
    pub terminal_fg: Hsla,
    pub terminal_cursor: Hsla,
    pub terminal_selection: Hsla,
    pub ansi: [Hsla; 16],
}

impl ThemePalette {
    /// macOS modern minimal dark palette (Zed / Warp inspired cool-slate depth).
    pub fn dark() -> Self {
        Self {
            is_dark: true,
            window_bg: rgb(0x101318).into(),
            sidebar_bg: rgb(0x141820).into(),
            sidebar_secondary_bg: rgb(0x171b24).into(),
            surface_bg: rgb(0x1e232f).into(),
            surface_hover_bg: rgb(0x262d3c).into(),
            surface_active_bg: rgb(0x2a354b).into(),
            border: rgb(0x272e3d).into(),
            border_subtle: rgb(0x1e2430).into(),
            resize_handle_hover: rgb(0x5894ff).into(),
            text_primary: rgb(0xe8eef5).into(),
            text_secondary: rgb(0x9ea9b8).into(),
            text_muted: rgb(0x697486).into(),
            accent: rgb(0x5894ff).into(),
            accent_soft_bg: rgba(0x5894ff28).into(),
            status_connected: rgb(0x3fb950).into(),
            status_connecting: rgb(0xe0a82e).into(),
            status_disconnected: rgb(0xf85149).into(),
            warning_bg: rgba(0xe0a82e24).into(),
            warning_fg: rgb(0xe8bd4c).into(),
            danger_fg: rgb(0xf85149).into(),
            terminal_bg: rgb(0x0d1016).into(),
            terminal_fg: rgb(0xe8eef5).into(),
            terminal_cursor: rgb(0x5894ff).into(),
            terminal_selection: rgba(0x5894ff48).into(),
            ansi: [
                rgb(0x1d222c).into(), // 0 black
                rgb(0xf85149).into(), // 1 red
                rgb(0x3fb950).into(), // 2 green
                rgb(0xd29922).into(), // 3 yellow
                rgb(0x58a6ff).into(), // 4 blue
                rgb(0xbc8cff).into(), // 5 magenta
                rgb(0x39c5cf).into(), // 6 cyan
                rgb(0xb1bac4).into(), // 7 white
                rgb(0x6e7681).into(), // 8 bright black
                rgb(0xff7b72).into(), // 9 bright red
                rgb(0x56d364).into(), // 10 bright green
                rgb(0xe3b341).into(), // 11 bright yellow
                rgb(0x79c0ff).into(), // 12 bright blue
                rgb(0xd2a8ff).into(), // 13 bright magenta
                rgb(0x56d4dd).into(), // 14 bright cyan
                rgb(0xf0f6fc).into(), // 15 bright white
            ],
        }
    }

    /// macOS modern minimal light palette (crisp paper contrast & refined borders).
    pub fn light() -> Self {
        Self {
            is_dark: false,
            window_bg: rgb(0xffffff).into(),
            sidebar_bg: rgb(0xf3f5f8).into(),
            sidebar_secondary_bg: rgb(0xf8f9fb).into(),
            surface_bg: rgb(0xeceff4).into(),
            surface_hover_bg: rgb(0xe2e7f0).into(),
            surface_active_bg: rgb(0xd7e5fc).into(),
            border: rgb(0xd5dbe5).into(),
            border_subtle: rgb(0xe6ebf2).into(),
            resize_handle_hover: rgb(0x0969da).into(),
            text_primary: rgb(0x1c2128).into(),
            text_secondary: rgb(0x545d68).into(),
            text_muted: rgb(0x88929e).into(),
            accent: rgb(0x0969da).into(),
            accent_soft_bg: rgba(0x0969da1f).into(),
            status_connected: rgb(0x1a7f37).into(),
            status_connecting: rgb(0x9a6700).into(),
            status_disconnected: rgb(0xcf222e).into(),
            warning_bg: rgba(0x9a67001a).into(),
            warning_fg: rgb(0x9a6700).into(),
            danger_fg: rgb(0xcf222e).into(),
            terminal_bg: rgb(0xfdfdfe).into(),
            terminal_fg: rgb(0x1c2128).into(),
            terminal_cursor: rgb(0x0969da).into(),
            terminal_selection: rgba(0x0969da33).into(),
            ansi: [
                rgb(0x24292f).into(), // 0 black
                rgb(0xcf222e).into(), // 1 red
                rgb(0x116329).into(), // 2 green
                rgb(0x4d2d00).into(), // 3 yellow
                rgb(0x0969da).into(), // 4 blue
                rgb(0x8250df).into(), // 5 magenta
                rgb(0x1b7c83).into(), // 6 cyan
                rgb(0x6e7781).into(), // 7 white
                rgb(0x57606a).into(), // 8 bright black
                rgb(0xa40e26).into(), // 9 bright red
                rgb(0x1a7f37).into(), // 10 bright green
                rgb(0x633c01).into(), // 11 bright yellow
                rgb(0x218bff).into(), // 12 bright blue
                rgb(0xa475f9).into(), // 13 bright magenta
                rgb(0x3192aa).into(), // 14 bright cyan
                rgb(0x8c959f).into(), // 15 bright white
            ],
        }
    }

    pub fn resolve(mode: ThemeMode, appearance: WindowAppearance) -> Self {
        if resolve_is_dark(mode, appearance) {
            Self::dark()
        } else {
            Self::light()
        }
    }

    /// Elevated floating panel / popover / modal card background.
    pub fn elevated_bg(&self) -> Hsla {
        if self.is_dark {
            rgb(0x191e28).into()
        } else {
            rgb(0xffffff).into()
        }
    }

    /// Dimmed fullscreen modal backdrop.
    pub fn modal_backdrop(&self) -> Hsla {
        if self.is_dark {
            rgba(0x07090db8).into()
        } else {
            rgba(0x10182852).into()
        }
    }

    /// Soft green badge fill for active/attached primary terminal indicators.
    pub fn connected_soft_bg(&self) -> Hsla {
        if self.is_dark {
            rgba(0x3fb95026).into()
        } else {
            rgba(0x1a7f371c).into()
        }
    }

    /// Soft red fill for danger buttons, disconnect banners, and error cards.
    pub fn danger_soft_bg(&self) -> Hsla {
        if self.is_dark {
            rgba(0xf8514924).into()
        } else {
            rgba(0xcf222e18).into()
        }
    }

    /// High-contrast solid primary CTA button text color (white on accent/danger fills).
    pub fn on_accent_fg(&self) -> Hsla {
        rgb(0xffffff).into()
    }

    /// Crisp subtle border for floating popovers and dialog cards.
    pub fn popover_border(&self) -> Hsla {
        if self.is_dark {
            rgb(0x323b4d).into()
        } else {
            rgb(0xcbd3df).into()
        }
    }

    /// GitHub Alert semantic colors (`NOTE`, `TIP`, `IMPORTANT`, `WARNING`, `CAUTION`).
    pub fn alert_colors(&self, tone: AlertTone) -> AlertColors {
        if self.is_dark {
            match tone {
                AlertTone::Note => AlertColors {
                    fg: rgb(0x58a6ff).into(),
                    bg: rgba(0x58a6ff1e).into(),
                    border: rgb(0x388bfd).into(),
                },
                AlertTone::Tip => AlertColors {
                    fg: rgb(0x3fb950).into(),
                    bg: rgba(0x3fb9501e).into(),
                    border: rgb(0x2ea043).into(),
                },
                AlertTone::Important => AlertColors {
                    fg: rgb(0xbc8cff).into(),
                    bg: rgba(0xbc8cff1e).into(),
                    border: rgb(0x8957e5).into(),
                },
                AlertTone::Warning => AlertColors {
                    fg: rgb(0xe3b341).into(),
                    bg: rgba(0xd2992222).into(),
                    border: rgb(0xbb8009).into(),
                },
                AlertTone::Caution => AlertColors {
                    fg: rgb(0xff7b72).into(),
                    bg: rgba(0xf8514922).into(),
                    border: rgb(0xda3633).into(),
                },
            }
        } else {
            match tone {
                AlertTone::Note => AlertColors {
                    fg: rgb(0x0969da).into(),
                    bg: rgba(0x0969da14).into(),
                    border: rgb(0x0969da).into(),
                },
                AlertTone::Tip => AlertColors {
                    fg: rgb(0x1a7f37).into(),
                    bg: rgba(0x1a7f3714).into(),
                    border: rgb(0x1a7f37).into(),
                },
                AlertTone::Important => AlertColors {
                    fg: rgb(0x8250df).into(),
                    bg: rgba(0x8250df14).into(),
                    border: rgb(0x8250df).into(),
                },
                AlertTone::Warning => AlertColors {
                    fg: rgb(0x9a6700).into(),
                    bg: rgba(0x9a670016).into(),
                    border: rgb(0xbf8700).into(),
                },
                AlertTone::Caution => AlertColors {
                    fg: rgb(0xcf222e).into(),
                    bg: rgba(0xcf222e14).into(),
                    border: rgb(0xcf222e).into(),
                },
            }
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Typography {
    pub ui_font_family: SharedString,
    pub mono_font_family: SharedString,
    pub mono_font_size: f32,
    pub mono_line_height: f32,
    pub ligatures: bool,
}

#[allow(dead_code)]
impl Typography {
    pub fn from_config(config: &AppConfig) -> Self {
        Self {
            ui_font_family: ".SystemUIFont".into(),
            mono_font_family: config.terminal.font_family.clone().into(),
            mono_font_size: config.terminal.font_size,
            mono_line_height: config.terminal.line_height,
            ligatures: config.terminal.ligatures,
        }
    }
}

pub fn resolve_is_dark(mode: ThemeMode, appearance: WindowAppearance) -> bool {
    match mode {
        ThemeMode::Dark => true,
        ThemeMode::Light => false,
        ThemeMode::System => matches!(
            appearance,
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        ),
    }
}

/// Synchronizes `gpui-component`'s global theme with `AppConfig::ui.theme` and window appearance.
pub fn sync_gpui_component_theme(
    mode: ThemeMode,
    ui_font_size: f32,
    appearance: WindowAppearance,
    window: Option<&mut Window>,
    cx: &mut App,
) {
    let target = if resolve_is_dark(mode, appearance) {
        gpui_component::ThemeMode::Dark
    } else {
        gpui_component::ThemeMode::Light
    };
    let rem_base = (ui_font_size.clamp(12.0, 24.0) + 2.0).clamp(14.0, 26.0);
    if let Some(win) = window {
        gpui_component::Theme::change(target, Some(win), cx);
        gpui_component::Theme::global_mut(cx).font_size = gpui::px(rem_base);
        win.set_rem_size(gpui::px(rem_base));
    } else {
        gpui_component::Theme::change(target, None, cx);
        gpui_component::Theme::global_mut(cx).font_size = gpui::px(rem_base);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_mode_resolves_dark_light_and_system() {
        assert!(resolve_is_dark(ThemeMode::Dark, WindowAppearance::Light));
        assert!(!resolve_is_dark(ThemeMode::Light, WindowAppearance::Dark));
        assert!(resolve_is_dark(ThemeMode::System, WindowAppearance::Dark));
        assert!(resolve_is_dark(
            ThemeMode::System,
            WindowAppearance::VibrantDark
        ));
        assert!(!resolve_is_dark(ThemeMode::System, WindowAppearance::Light));
        assert!(!resolve_is_dark(
            ThemeMode::System,
            WindowAppearance::VibrantLight
        ));
    }

    #[test]
    fn dark_and_light_palettes_have_distinct_surfaces_and_alerts() {
        let dark = ThemePalette::dark();
        let light = ThemePalette::light();
        assert!(dark.is_dark);
        assert!(!light.is_dark);
        assert_ne!(dark.window_bg, light.window_bg);
        assert_ne!(dark.sidebar_bg, light.sidebar_bg);
        let note_dark = dark.alert_colors(AlertTone::Note);
        let caution_light = light.alert_colors(AlertTone::Caution);
        assert_ne!(note_dark.fg, caution_light.fg);
    }
}

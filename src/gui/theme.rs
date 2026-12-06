//! Look of the GUI: fonts (with a Korean fallback), text sizes, spacing, corner radius and colours.

use eframe::egui::{self, Color32, CornerRadius, FontFamily, FontId, TextStyle, ThemePreference};
use std::sync::Arc;

/// Colours shared by the widgets. `accent`, `ok`, `warn` and `danger` are the same in both themes.
#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub accent: Color32,
    pub ok: Color32,
    pub warn: Color32,
    pub danger: Color32,
    /// Secondary text (captions, step headers).
    pub muted: Color32,
    /// Background of card rows, slightly off the panel colour.
    pub card: Color32,
}

pub fn palette(dark: bool) -> Palette {
    Palette {
        accent: Color32::from_rgb(0x4A, 0x8C, 0xF0),
        ok: Color32::from_rgb(0x3C, 0xB4, 0x5A),
        warn: Color32::from_rgb(0xE9, 0xA2, 0x3B),
        danger: Color32::from_rgb(0xE0, 0x60, 0x60),
        muted: if dark { Color32::from_rgb(0x9C, 0xA3, 0xAF) } else { Color32::from_rgb(0x6B, 0x72, 0x80) },
        card: if dark { Color32::from_rgb(0x2A, 0x2E, 0x36) } else { Color32::from_rgb(0xF1, 0xF3, 0xF6) },
    }
}

/// Applies fonts, text styles, spacing, corner radius and the follow-the-system theme.
pub fn install(ctx: &egui::Context) {
    install_korean_font(ctx);
    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (TextStyle::Heading, FontId::new(20.0, FontFamily::Proportional)),
            (TextStyle::Body, FontId::new(14.0, FontFamily::Proportional)),
            (TextStyle::Button, FontId::new(14.0, FontFamily::Proportional)),
            (TextStyle::Small, FontId::new(12.0, FontFamily::Proportional)),
            (TextStyle::Monospace, FontId::new(12.0, FontFamily::Monospace)),
        ]
        .into();
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
        let w = &mut style.visuals.widgets;
        for v in [&mut w.noninteractive, &mut w.inactive, &mut w.hovered, &mut w.active, &mut w.open] {
            v.corner_radius = CornerRadius::same(8);
        }
    });
    ctx.set_theme(ThemePreference::System);
}

/// egui's built-in fonts have no Hangul. Adds the system Korean font as a fallback so
/// Korean labels and log lines render instead of showing boxes.
pub fn install_korean_font(ctx: &egui::Context) {
    const CANDIDATES: &[&str] = if cfg!(windows) {
        &[r"C:\Windows\Fonts\malgun.ttf", r"C:\Windows\Fonts\gulim.ttc"]
    } else {
        &["/System/Library/Fonts/AppleSDGothicNeo.ttc", "/System/Library/Fonts/Supplemental/AppleGothic.ttf"]
    };
    let Some(bytes) = CANDIDATES.iter().find_map(|p| std::fs::read(p).ok()) else {
        log::warn!("no Korean system font found; Hangul may not display");
        return;
    };
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert("korean".into(), Arc::new(egui::FontData::from_owned(bytes)));
    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        fonts.families.entry(family).or_default().push("korean".into());
    }
    ctx.set_fonts(fonts);
}

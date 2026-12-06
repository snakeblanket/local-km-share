//! Draws the app and tray icons into `assets/icons/`. Run with `cargo run --example make_icons`.
//!
//! - `app-1024.png` and `app.ico` (16/32/48/256 px PNG entries, ICO container written by hand)
//! - `tray-mac-*.rgba`: 44×44 template images (black + alpha), raw RGBA8, no header
//! - `tray-win-*.rgba`: 32×32 colour images, raw RGBA8, no header
//!
//! Every size is drawn from vectors (not downscaled) so small icons stay crisp.

use std::path::{Path, PathBuf};
use tiny_skia::{
    BlendMode, Color, FillRule, GradientStop, LinearGradient, Paint, PathBuilder, Pixmap, Point, Rect, SpreadMode,
    Stroke, Transform,
};

const ACCENT: (u8, u8, u8) = (0x4A, 0x8C, 0xF0);
const WARN: (u8, u8, u8) = (0xE9, 0xA2, 0x3B);
const SLATE_TOP: (u8, u8, u8) = (0x1F, 0x29, 0x37);
const SLATE_BOTTOM: (u8, u8, u8) = (0x11, 0x18, 0x27);
const SCREEN_LINE: (u8, u8, u8) = (0xE5, 0xE7, 0xEB);

fn rgb((r, g, b): (u8, u8, u8)) -> Color {
    Color::from_rgba8(r, g, b, 255)
}

fn main() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/icons");
    std::fs::create_dir_all(&dir).expect("create assets/icons");

    let png = app_icon(1024).encode_png().expect("encode png");
    write(&dir.join("app-1024.png"), &png);

    let entries: Vec<(u32, Vec<u8>)> =
        [16, 32, 48, 256].iter().map(|&s| (s, app_icon(s).encode_png().expect("encode png"))).collect();
    write(&dir.join("app.ico"), &ico(&entries));

    for state in State::ALL {
        write(&dir.join(format!("tray-mac-{}.rgba", state.name())), &straight_rgba(&tray(state, 44, Style::Mac)));
    }
    for state in State::ALL {
        write(&dir.join(format!("tray-win-{}.rgba", state.name())), &straight_rgba(&tray(state, 32, Style::Win)));
    }
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::write(path, bytes).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
    println!("{}", path.display());
}

/// ICO container: 6-byte header, one 16-byte entry per image, then the PNG data.
fn ico(entries: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type: icon
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * entries.len() as u32;
    for (size, data) in entries {
        let dim = if *size >= 256 { 0 } else { *size as u8 }; // 0 means 256
        out.extend_from_slice(&[dim, dim, 0, 0]); // width, height, palette, reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += data.len() as u32;
    }
    for (_, data) in entries {
        out.extend_from_slice(data);
    }
    out
}

/// tiny-skia stores premultiplied pixels; the app hands straight RGBA to the tray.
fn straight_rgba(p: &Pixmap) -> Vec<u8> {
    p.pixels()
        .iter()
        .flat_map(|px| {
            let c = px.demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        })
        .collect()
}

// ---------------------------------------------------------------- shapes

fn rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> tiny_skia::Path {
    let r = r.min(w / 2.0).min(h / 2.0);
    // Circle approximation constant for cubic Béziers.
    let k = r * 0.552_284_8;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish().expect("rounded rect")
}

fn rect(x: f32, y: f32, w: f32, h: f32) -> tiny_skia::Path {
    PathBuilder::from_rect(Rect::from_xywh(x, y, w, h).expect("rect"))
}

fn paint(c: Color) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(c);
    p.anti_alias = true;
    p
}

fn clear_paint() -> Paint<'static> {
    let mut p = paint(Color::BLACK);
    p.blend_mode = BlendMode::Clear;
    p
}

fn stroke(width: f32) -> Stroke {
    Stroke { width, ..Stroke::default() }
}

// ---------------------------------------------------------------- app icon (1024 design units)

fn app_icon(size: u32) -> Pixmap {
    let mut pm = Pixmap::new(size, size).expect("pixmap");
    let t = Transform::from_scale(size as f32 / 1024.0, size as f32 / 1024.0);

    // Background: rounded square, radius 22%, slate gradient top to bottom.
    let bg = rounded_rect(0.0, 0.0, 1024.0, 1024.0, 1024.0 * 0.22);
    let bg_paint = Paint {
        anti_alias: true,
        shader: LinearGradient::new(
            Point::from_xy(0.0, 0.0),
            Point::from_xy(0.0, 1024.0),
            vec![GradientStop::new(0.0, rgb(SLATE_TOP)), GradientStop::new(1.0, rgb(SLATE_BOTTOM))],
            SpreadMode::Pad,
            Transform::identity(),
        )
        .expect("gradient"),
        ..Paint::default()
    };
    pm.fill_path(&bg, &bg_paint, FillRule::Winding, t, None);

    // Two monitors side by side: screen, neck, base. The left one is accent-filled.
    let line = 44.0;
    let (sw, sh, sy, radius) = (310.0, 230.0, 340.0, 34.0);
    for (i, sx) in [152.0, 562.0].into_iter().enumerate() {
        let colour = rgb(if i == 0 { ACCENT } else { SCREEN_LINE });
        let screen = rounded_rect(sx, sy, sw, sh, radius);
        if i == 0 {
            pm.fill_path(&screen, &paint(rgb(ACCENT)), FillRule::Winding, t, None);
        }
        pm.stroke_path(&screen, &paint(colour), &stroke(line), t, None);
        let cx = sx + sw / 2.0;
        pm.fill_path(&rect(cx - 22.0, sy + sh + line / 2.0, 44.0, 70.0), &paint(colour), FillRule::Winding, t, None);
        let base = rounded_rect(cx - 90.0, sy + sh + line / 2.0 + 62.0, 180.0, 40.0, 20.0);
        pm.fill_path(&base, &paint(colour), FillRule::Winding, t, None);
    }

    // Cursor arrow: tip inside the left screen, body crossing the gap onto the right one.
    let arrow = cursor_arrow(430.0, 410.0, 17.0);
    let mut outline = stroke(28.0);
    outline.line_join = tiny_skia::LineJoin::Round;
    pm.stroke_path(&arrow, &paint(rgb(SLATE_BOTTOM)), &outline, t, None);
    pm.fill_path(&arrow, &paint(Color::WHITE), FillRule::Winding, t, None);
    pm
}

/// Classic pointer arrow with its tip at (x, y); `s` is the size of one design unit.
fn cursor_arrow(x: f32, y: f32, s: f32) -> tiny_skia::Path {
    const PTS: [(f32, f32); 7] =
        [(0.0, 0.0), (0.0, 16.0), (3.8, 12.4), (6.6, 18.8), (9.2, 17.7), (6.4, 11.4), (11.6, 11.4)];
    let mut pb = PathBuilder::new();
    for (i, (px, py)) in PTS.iter().enumerate() {
        let (px, py) = (x + px * s, y + py * s);
        if i == 0 {
            pb.move_to(px, py)
        } else {
            pb.line_to(px, py)
        }
    }
    pb.close();
    pb.finish().expect("arrow")
}

// ---------------------------------------------------------------- tray icons (44 design units)

#[derive(Clone, Copy, PartialEq)]
enum State {
    Connected,
    Connecting,
    Paused,
    Attention,
}

impl State {
    const ALL: [State; 4] = [State::Connected, State::Connecting, State::Paused, State::Attention];

    fn name(self) -> &'static str {
        match self {
            State::Connected => "connected",
            State::Connecting => "connecting",
            State::Paused => "paused",
            State::Attention => "attention",
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Style {
    /// macOS template image: pure black, shape carried by alpha.
    Mac,
    /// Windows: accent strokes with white fill (readable on dark and light taskbars).
    Win,
}

fn tray(state: State, size: u32, style: Style) -> Pixmap {
    let mut pm = Pixmap::new(size, size).expect("pixmap");
    let t = Transform::from_scale(size as f32 / 44.0, size as f32 / 44.0);
    let ink = if style == Style::Mac { Color::BLACK } else { rgb(ACCENT) };
    let line = 3.0;

    // Two small monitors: screen plus a short base bar.
    for sx in [4.0, 25.0] {
        let screen = rounded_rect(sx, 12.0, 15.0, 13.0, 2.5);
        let filled = state == State::Connected;
        match (filled, style) {
            (true, _) => pm.fill_path(&screen, &paint(ink), FillRule::Winding, t, None),
            (false, Style::Win) => pm.fill_path(&screen, &paint(Color::WHITE), FillRule::Winding, t, None),
            (false, Style::Mac) => {}
        }
        pm.stroke_path(&screen, &paint(ink), &stroke(line), t, None);
        let base = rounded_rect(sx + 3.5, 29.0, 8.0, 3.0, 1.5);
        pm.fill_path(&base, &paint(ink), FillRule::Winding, t, None);
    }

    match state {
        State::Paused => {
            // Diagonal slash with a transparent gap around it so it reads over the outlines.
            let mut pb = PathBuilder::new();
            pb.move_to(10.0, 38.0);
            pb.line_to(34.0, 6.0);
            let slash = pb.finish().expect("slash");
            let mut gap = stroke(line + 4.0);
            gap.line_cap = tiny_skia::LineCap::Round;
            pm.stroke_path(&slash, &clear_paint(), &gap, t, None);
            let mut bar = stroke(line);
            bar.line_cap = tiny_skia::LineCap::Round;
            pm.stroke_path(&slash, &paint(ink), &bar, t, None);
        }
        State::Attention => {
            // "!" badge at the top right, separated from the screen by a transparent ring.
            let (cx, cy, r) = (37.0, 8.0, 6.5);
            let ring = PathBuilder::from_circle(cx, cy, r + 2.0).expect("ring");
            pm.fill_path(&ring, &clear_paint(), FillRule::Winding, t, None);
            let badge = PathBuilder::from_circle(cx, cy, r).expect("badge");
            let badge_ink = if style == Style::Mac { Color::BLACK } else { rgb(WARN) };
            pm.fill_path(&badge, &paint(badge_ink), FillRule::Winding, t, None);
            // The mark is knocked out on mac (template) and white on Windows.
            let mark = if style == Style::Mac { clear_paint() } else { paint(Color::WHITE) };
            pm.fill_path(&rounded_rect(cx - 1.25, cy - 4.5, 2.5, 5.5, 1.25), &mark, FillRule::Winding, t, None);
            let dot = PathBuilder::from_circle(cx, cy + 3.3, 1.3).expect("dot");
            pm.fill_path(&dot, &mark, FillRule::Winding, t, None);
        }
        State::Connected | State::Connecting => {}
    }
    pm
}

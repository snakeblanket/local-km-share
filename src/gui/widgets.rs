//! Reusable widgets for the onboarding and settings screens. Colours come from `theme::palette`.

use super::model::code_input_filter;
use super::theme::{palette, Palette};
use crate::input::Edge;
use crate::protocol::Os;
use eframe::egui::{
    self, Align2, Button, Color32, CursorIcon, FontFamily, FontId, Frame, Rect, Response,
    RichText, Sense, Shape, Stroke, StrokeKind, TextEdit, Ui, UiBuilder, Vec2,
};

fn colors(ui: &Ui) -> Palette {
    palette(ui.visuals().dark_mode)
}

/// iOS-style switch; accent track when on. Flips `on` when clicked.
pub fn toggle(ui: &mut Ui, on: &mut bool) -> Response {
    let size = egui::vec2(40.0, 22.0);
    let (rect, mut response) = ui.allocate_exact_size(size, Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Switch, ui.is_enabled(), *on, ""));
    if ui.is_rect_visible(rect) {
        let t = ui.ctx().animate_bool_responsive(response.id, *on);
        let off = ui.visuals().widgets.inactive.bg_fill;
        let track = egui::lerp(egui::Rgba::from(off)..=egui::Rgba::from(colors(ui).accent), t);
        let painter = ui.painter();
        let radius = rect.height() / 2.0;
        painter.rect_filled(rect, radius, Color32::from(track));
        let knob_x = egui::lerp((rect.left() + radius)..=(rect.right() - radius), t);
        painter.circle_filled(egui::pos2(knob_x, rect.center().y), radius - 2.5, Color32::WHITE);
    }
    response
}

/// Filled accent button with white text.
pub fn primary(ui: &mut Ui, text: &str) -> Response {
    ui.add(Button::new(RichText::new(text).color(Color32::WHITE)).fill(colors(ui).accent))
}

pub fn secondary(ui: &mut Ui, text: &str) -> Response {
    ui.add(Button::new(text))
}

/// Frameless button with red text, for destructive actions.
pub fn danger(ui: &mut Ui, text: &str) -> Response {
    ui.add(Button::new(RichText::new(text).color(colors(ui).danger)).frame(false))
}

/// Six digit boxes drawn over one hidden single-line `TextEdit`, so typing, paste and
/// backspace behave like a normal text field. The text is kept to six digits
/// (`code_input_filter`), the field takes focus when first shown (or re-enabled), and the
/// box holding the caret is outlined in the accent colour.
pub fn code_boxes(ui: &mut Ui, code: &mut String, enabled: bool) -> Response {
    const BOXES: usize = 6;
    let (box_w, box_h, gap) = (40.0, 48.0, 8.0);
    let size = egui::vec2(BOXES as f32 * box_w + (BOXES - 1) as f32 * gap, box_h);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let id = ui.scope_id().with("code_boxes");

    // The real text field covers the boxes but paints nothing visible.
    let mut child = ui.new_child(UiBuilder::new().max_rect(rect));
    if !enabled {
        child.disable();
    }
    let v = child.visuals_mut();
    v.text_cursor.stroke = Stroke::NONE;
    v.selection.bg_fill = Color32::TRANSPARENT;
    v.selection.stroke = Stroke::NONE;
    let output = TextEdit::singleline(code)
        .id(id)
        .frame(Frame::NONE)
        .text_color(Color32::TRANSPARENT)
        .desired_width(rect.width())
        .min_size(rect.size())
        // No char_limit: it would cut "123-456" to "123-45" before the filter drops the
        // separator. The filter alone keeps the first six digits.
        .show(&mut child);
    let response = output.response.response;
    if response.changed() {
        *code = code_input_filter(code);
    }
    // Take focus on the first frame the boxes are shown, or when they become enabled.
    let frame = ui.ctx().cumulative_frame_nr();
    let seen_id = id.with("seen");
    let last: Option<(u64, bool)> = ui.ctx().data(|d| d.get_temp(seen_id));
    let just_shown = last.is_none_or(|(f, was_enabled)| f + 1 < frame || !was_enabled);
    ui.ctx().data_mut(|d| d.insert_temp(seen_id, (frame, enabled)));
    if enabled && just_shown {
        response.request_focus();
    } else if !enabled && response.has_focus() {
        response.surrender_focus();
    }

    let c = colors(ui);
    let visuals = ui.visuals();
    let focused = response.has_focus();
    let caret = output.cursor_range.map_or(code.chars().count(), |r| r.primary.index.0).min(BOXES - 1);
    let text_color = if enabled { visuals.strong_text_color() } else { visuals.weak_text_color() };
    let painter = ui.painter();
    let mut digits = code.chars();
    for i in 0..BOXES {
        let min = rect.min + egui::vec2(i as f32 * (box_w + gap), 0.0);
        let cell = Rect::from_min_size(min, egui::vec2(box_w, box_h));
        let stroke = if focused && i == caret {
            Stroke::new(2.0, c.accent)
        } else {
            visuals.widgets.noninteractive.bg_stroke
        };
        painter.rect_filled(cell, 8, visuals.extreme_bg_color);
        painter.rect_stroke(cell, 8, stroke, StrokeKind::Inside);
        if let Some(d) = digits.next() {
            painter.text(cell.center(), Align2::CENTER_CENTER, d, FontId::new(22.0, FontFamily::Monospace), text_color);
        }
    }
    response
}

/// Card row for a discovered device: OS glyph, name, and "Windows · ID a1b2c3" below.
/// Clickable over its whole width; outlined in accent when hovered.
pub fn device_row(ui: &mut Ui, name: &str, os: Os, short_id: &str) -> Response {
    let c = colors(ui);
    let inner = Frame::NONE.fill(c.card).corner_radius(8).inner_margin(12).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            let (glyph, _) = ui.allocate_exact_size(egui::vec2(24.0, 24.0), Sense::hover());
            paint_os_glyph(ui, glyph, os, c.muted);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(RichText::new(name).strong());
                let os_name = match os {
                    Os::Windows => "Windows",
                    Os::MacOS => "macOS",
                };
                ui.label(RichText::new(format!("{os_name} · ID {short_id}")).small().color(c.muted));
            });
        });
    });
    let rect = inner.response.rect;
    let response = ui.interact(rect, ui.scope_id().with(("device_row", short_id)), Sense::click());
    if response.hovered() {
        ui.painter().rect_stroke(rect, 8, Stroke::new(1.5, c.accent), StrokeKind::Inside);
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    response
}

/// Simple generic glyphs (not vendor logos): four tiles for Windows, a laptop for macOS.
fn paint_os_glyph(ui: &Ui, rect: Rect, os: Os, color: Color32) {
    let p = ui.painter();
    let r = rect.shrink(3.0);
    match os {
        Os::Windows => {
            let half = (r.width() - 2.0) / 2.0;
            for (dx, dy) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
                let min = r.min + egui::vec2(dx * (half + 2.0), dy * (half + 2.0));
                p.rect_filled(Rect::from_min_size(min, egui::vec2(half, half)), 1, color);
            }
        }
        Os::MacOS => {
            let screen = Rect::from_min_max(r.min + egui::vec2(2.0, 1.0), egui::pos2(r.max.x - 2.0, r.max.y - 5.0));
            p.rect_stroke(screen, 2, Stroke::new(2.0, color), StrokeKind::Inside);
            let base = Rect::from_min_max(egui::pos2(r.min.x, r.max.y - 3.0), r.max);
            p.rect_filled(base, 1, color);
        }
    }
}

/// Screen arrangement: this computer's screen centred (solid accent border), the peer's
/// screen dashed beside it at `edge`. When `interactive`, the peer can be dragged; on release
/// it snaps to the nearest side and the new edge is returned if it differs from `edge`.
pub fn layout_canvas(ui: &mut Ui, me: &str, peer: &str, edge: Edge, interactive: bool) -> Option<Edge> {
    let screen = egui::vec2(96.0, 60.0);
    let gap = 8.0;
    let size = egui::vec2(ui.available_width().min(320.0), 3.0 * screen.y + 2.0 * gap + 16.0);
    let (canvas, _) = ui.allocate_exact_size(size, Sense::hover());
    let c = colors(ui);
    let id = ui.scope_id().with("layout_canvas");

    let me_rect = Rect::from_center_size(canvas.center(), screen);
    let step = screen + Vec2::splat(gap);
    let home = me_rect.translate(match edge {
        Edge::Left => egui::vec2(-step.x, 0.0),
        Edge::Right => egui::vec2(step.x, 0.0),
        Edge::Top => egui::vec2(0.0, -step.y),
        Edge::Bottom => egui::vec2(0.0, step.y),
    });

    // Drag offset of the peer screen from its home position, kept between frames.
    let offset_id = id.with("offset");
    let mut offset: Vec2 = ui.ctx().data(|d| d.get_temp(offset_id)).unwrap_or_default();
    let sense = if interactive { Sense::drag() } else { Sense::hover() };
    let peer_response = ui.interact(home.translate(offset), id.with("peer"), sense);
    let mut result = None;
    if interactive {
        if peer_response.dragged() {
            offset += peer_response.drag_delta();
            // Keep the dragged screen inside the canvas.
            let moved = home.translate(offset);
            offset.x += (canvas.left() - moved.left()).max(0.0) - (moved.right() - canvas.right()).max(0.0);
            offset.y += (canvas.top() - moved.top()).max(0.0) - (moved.bottom() - canvas.bottom()).max(0.0);
            ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
        } else if peer_response.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::Grab);
        }
        if peer_response.drag_stopped() {
            let d = home.translate(offset).center() - me_rect.center();
            let snapped = snap_edge(d.x, d.y);
            offset = Vec2::ZERO;
            if snapped != edge {
                result = Some(snapped);
            }
        }
        ui.ctx().data_mut(|d| d.insert_temp(offset_id, offset));
    }
    let peer_rect = home.translate(offset);

    let visuals = ui.visuals();
    let painter = ui.painter_at(canvas);
    let font = FontId::new(12.0, FontFamily::Proportional);
    painter.rect_filled(me_rect, 8, c.accent.gamma_multiply(0.15));
    painter.rect_stroke(me_rect, 8, Stroke::new(2.0, c.accent), StrokeKind::Inside);
    painter.text(me_rect.center(), Align2::CENTER_CENTER, me, font.clone(), visuals.strong_text_color());

    let r = peer_rect.shrink(1.0);
    let outline = [r.left_top(), r.right_top(), r.right_bottom(), r.left_bottom(), r.left_top()];
    let dash_color = if peer_response.hovered() || peer_response.dragged() { c.accent } else { c.muted };
    painter.rect_filled(peer_rect, 8, c.card);
    painter.extend(Shape::dashed_line(&outline, Stroke::new(1.5, dash_color), 6.0, 4.0));
    painter.text(peer_rect.center(), Align2::CENTER_CENTER, peer, font, visuals.text_color());
    result
}

/// Side of this screen that a peer at offset (dx, dy) from its centre belongs to.
/// Ties go horizontal; (0, 0) gives `Right`.
pub fn snap_edge(dx: f32, dy: f32) -> Edge {
    if dx.abs() >= dy.abs() {
        if dx >= 0.0 {
            Edge::Right
        } else {
            Edge::Left
        }
    } else if dy > 0.0 {
        Edge::Bottom
    } else {
        Edge::Top
    }
}

/// "2 / 4 · 기기 찾기": step counter and label, small and muted.
pub fn step_header(ui: &mut Ui, n: u8, label: &str) {
    ui.label(RichText::new(format!("{n} / 4 · {label}")).small().color(colors(ui).muted));
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::Pos2;

    #[test]
    fn snap_edge_cases() {
        assert_eq!(snap_edge(120.0, 10.0), Edge::Right);
        assert_eq!(snap_edge(-120.0, 30.0), Edge::Left);
        assert_eq!(snap_edge(5.0, -90.0), Edge::Top);
        assert_eq!(snap_edge(-5.0, 90.0), Edge::Bottom);
        assert_eq!(snap_edge(50.0, 50.0), Edge::Right);
        assert_eq!(snap_edge(0.0, 0.0), Edge::Right);
    }

    #[test]
    fn icons_have_expected_size() {
        let mac: [&[u8]; 4] = [
            include_bytes!("../../assets/icons/tray-mac-connected.rgba"),
            include_bytes!("../../assets/icons/tray-mac-connecting.rgba"),
            include_bytes!("../../assets/icons/tray-mac-paused.rgba"),
            include_bytes!("../../assets/icons/tray-mac-attention.rgba"),
        ];
        let win: [&[u8]; 4] = [
            include_bytes!("../../assets/icons/tray-win-connected.rgba"),
            include_bytes!("../../assets/icons/tray-win-connecting.rgba"),
            include_bytes!("../../assets/icons/tray-win-paused.rgba"),
            include_bytes!("../../assets/icons/tray-win-attention.rgba"),
        ];
        for b in mac {
            assert_eq!(b.len(), 44 * 44 * 4);
        }
        for b in win {
            assert_eq!(b.len(), 32 * 32 * 4);
        }
    }

    /// The app icon PNG and every ICO entry decode at their declared sizes.
    /// (Uses tiny-skia, a dev-dependency also used by `examples/make_icons.rs`.)
    #[test]
    fn app_icon_files_are_valid() {
        let png = tiny_skia::Pixmap::decode_png(include_bytes!("../../assets/icons/app-1024.png")).unwrap();
        assert_eq!((png.width(), png.height()), (1024, 1024));

        let ico: &[u8] = include_bytes!("../../assets/icons/app.ico");
        let u16_at = |i: usize| u16::from_le_bytes([ico[i], ico[i + 1]]);
        let u32_at = |i: usize| u32::from_le_bytes([ico[i], ico[i + 1], ico[i + 2], ico[i + 3]]) as usize;
        assert_eq!((u16_at(0), u16_at(2), u16_at(4)), (0, 1, 4));
        for (n, expected) in [16, 32, 48, 256].into_iter().enumerate() {
            let entry = 6 + 16 * n;
            let dim = if ico[entry] == 0 { 256 } else { ico[entry] as u32 };
            assert_eq!(dim, expected);
            let (len, offset) = (u32_at(entry + 8), u32_at(entry + 12));
            let img = tiny_skia::Pixmap::decode_png(&ico[offset..offset + len]).unwrap();
            assert_eq!((img.width(), img.height()), (expected, expected));
        }
    }

    /// A pasted code with a separator keeps all six digits: the filter, not a raw
    /// character limit, does the truncating. Headless: frame 1 focuses the field, frame 2 pastes.
    #[test]
    fn code_boxes_paste_formatted() {
        for pasted in ["123-456", "123 456", " 12 34 56 78"] {
            let ctx = egui::Context::default();
            let mut code = String::new();
            let input = |events: Vec<egui::Event>| egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(800.0, 600.0))),
                focused: true,
                events,
                ..Default::default()
            };
            for events in [vec![], vec![egui::Event::Paste(pasted.into())]] {
                let mut out = ctx.run_ui(input(events), |ui| {
                    code_boxes(ui, &mut code, true);
                });
                out.textures_delta.clear(); // no renderer here
            }
            assert_eq!(code, "123456", "pasted {pasted:?}");
        }
    }
}

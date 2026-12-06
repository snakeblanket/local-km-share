//! The first-run guide: permissions, find a device, the pairing code, and the layout.

use super::i18n::{fill, Lang, T};
use super::model::{parse_manual_addr, short_id, Action, Model, Pairing, Screen, Step, Tab};
use super::theme::palette;
use super::widgets::{code_boxes, device_row, layout_canvas, primary, secondary, step_header};
use crate::platform::PermissionStatus;
use eframe::egui::{self, Align, FontFamily, FontId, Layout, RichText, Ui};
use std::time::Instant;

/// Text the guide keeps between frames.
#[derive(Default)]
pub struct OnboardingUi {
    /// Digits typed into the code boxes.
    pub code: String,
    /// The "enter address manually" field.
    pub manual: String,
    /// The manual address did not parse.
    pub manual_error: bool,
}

/// Draws the current onboarding step; returns what the user did.
pub fn show(ui: &mut Ui, m: &Model, lang: Lang, perms: PermissionStatus, st: &mut OnboardingUi) -> Vec<Action> {
    let mut out = Vec::new();
    let Screen::Onboarding(step) = m.screen else { return out };
    if step != Step::EnterCode {
        st.code.clear();
    }
    match step {
        Step::Permissions => permissions(ui, lang, perms, &mut out),
        Step::FindDevice => find_device(ui, m, lang, st, &mut out),
        Step::EnterCode => enter_code(ui, m, lang, st, &mut out),
        Step::ShowCode => show_code(ui, m, lang, &mut out),
        Step::Layout => layout(ui, m, lang, &mut out),
    }
    footer(ui, m, lang, step, &mut out);
    out
}

/// The bottom line of every step: this device (on the device list) and a link to the
/// troubleshooting tab, reachable before the first pairing (firewall, log, broken config).
fn footer(ui: &mut Ui, m: &Model, lang: Lang, step: Step, out: &mut Vec<Action>) {
    ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
        ui.horizontal(|ui| {
            if let (Step::FindDevice, Some((id, name))) = (step, &m.me) {
                ui.label(muted(ui, &fill(T::ThisDevice.s(lang), &format!("{name} · ID {}", short_id(id)))).small());
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let c = palette(ui.visuals().dark_mode);
                if ui.link(RichText::new(T::TabTrouble.s(lang)).small().color(c.accent)).clicked() {
                    out.push(Action::OpenSettings(Tab::Troubleshoot));
                }
            });
        });
    });
}

fn muted(ui: &Ui, text: &str) -> RichText {
    RichText::new(text).color(palette(ui.visuals().dark_mode).muted)
}

fn warn(ui: &Ui, text: &str) -> RichText {
    RichText::new(text).color(palette(ui.visuals().dark_mode).warn)
}

/// A row of buttons on the right.
fn buttons(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    ui.add_space(8.0);
    ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), 32.0), Layout::right_to_left(Align::Center), add);
}

fn permissions(ui: &mut Ui, lang: Lang, perms: PermissionStatus, out: &mut Vec<Action>) {
    step_header(ui, 1, T::StepPermissions.s(lang));
    if cfg!(target_os = "macos") {
        ui.heading(T::PermTitle.s(lang));
        ui.add_space(8.0);
        let c = palette(ui.visuals().dark_mode);
        use crate::platform::Perm;
        for (perm, ok, name) in [
            (Perm::Accessibility, perms.accessibility, T::PermAccessibility),
            (Perm::InputMonitoring, perms.input_monitoring, T::PermInput),
        ] {
            ui.horizontal(|ui| {
                if ok {
                    ui.label(RichText::new("✓").color(c.ok));
                } else {
                    ui.label(RichText::new("○").color(c.warn));
                }
                ui.label(name.s(lang));
                if !ok && ui.link(RichText::new(T::PermOpen.s(lang)).color(c.accent)).clicked() {
                    crate::platform::request_permission(perm);
                    crate::platform::open_permission_settings(perm);
                }
            });
        }
        ui.horizontal(|ui| {
            ui.label(muted(ui, "•"));
            ui.label(T::PermNetwork.s(lang));
            ui.label(muted(ui, T::PermNetworkNote.s(lang)).small());
        });
        ui.add_space(8.0);
        ui.label(muted(ui, T::PermAuto.s(lang)));
    } else {
        ui.heading(T::PermWindowsTitle.s(lang));
        ui.add_space(8.0);
        ui.label(T::PermWindowsBody.s(lang));
    }
    let ready = perms.accessibility && perms.input_monitoring;
    buttons(ui, |ui| {
        if ui.add_enabled_ui(ready, |ui| primary(ui, T::Next.s(lang))).inner.clicked() {
            out.push(Action::PermissionsOk);
        }
    });
}

fn find_device(ui: &mut Ui, m: &Model, lang: Lang, st: &mut OnboardingUi, out: &mut Vec<Action>) {
    step_header(ui, 2, T::StepFind.s(lang));
    ui.heading(T::FindTitle.s(lang));
    ui.label(muted(ui, T::FindSub.s(lang)));

    match &m.pairing {
        Pairing::Failed { error, name } => {
            ui.horizontal_wrapped(|ui| {
                ui.label(warn(ui, &fill(error.s(lang), name)));
                if secondary(ui, T::Retry.s(lang)).clicked() {
                    out.push(Action::RetryPairingMode);
                }
            });
        }
        Pairing::Dialing { name } => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(format!("{name} · {}", T::StConnecting.s(lang)));
                if secondary(ui, T::Cancel.s(lang)).clicked() {
                    out.push(Action::CancelPairing);
                }
            });
        }
        _ => {}
    }

    egui::ScrollArea::vertical().max_height(170.0).auto_shrink([false, true]).show(ui, |ui| {
        for f in &m.found {
            if device_row(ui, &f.name, f.os, &short_id(&f.id)).clicked() {
                out.push(Action::PickDevice(f.id.clone()));
            }
        }
    });
    if m.hint(Instant::now()) == Some(T::NoDevicesYet) {
        ui.label(muted(ui, T::NoDevicesYet.s(lang)).small());
    }

    egui::CollapsingHeader::new(T::ManualAddr.s(lang)).id_salt("manual_addr").show(ui, |ui| {
        ui.horizontal(|ui| {
            let field = ui.add(
                egui::TextEdit::singleline(&mut st.manual).hint_text(T::ManualAddrHint.s(lang)).desired_width(240.0),
            );
            if field.changed() {
                st.manual_error = false;
            }
            let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if secondary(ui, T::Connect.s(lang)).clicked() || enter {
                if parse_manual_addr(&st.manual).is_some() {
                    st.manual_error = false;
                    out.push(Action::ManualAddr(st.manual.clone()));
                } else {
                    st.manual_error = true;
                }
            }
        });
        if st.manual_error {
            ui.label(warn(ui, T::ManualAddrBad.s(lang)));
        }
    });

}

fn enter_code(ui: &mut Ui, m: &Model, lang: Lang, st: &mut OnboardingUi, out: &mut Vec<Action>) {
    let Pairing::NeedsCode { name, error, submitted } = &m.pairing else { return };
    // A wrong code came back for the six digits shown: start over with empty boxes.
    if error.is_some() && !*submitted && st.code.chars().count() == 6 {
        st.code.clear();
    }
    step_header(ui, 3, T::StepCode.s(lang));
    ui.heading(fill(T::CodeTitle.s(lang), name));
    ui.add_space(16.0);
    ui.vertical_centered(|ui| {
        if code_boxes(ui, &mut st.code, !*submitted).changed() {
            out.push(Action::CodeChanged(st.code.clone()));
        }
    });
    ui.add_space(12.0);
    ui.label(muted(ui, T::CodeSub.s(lang)));
    if let Some(e) = error {
        ui.label(warn(ui, &fill(e.s(lang), name)));
    }
    buttons(ui, |ui| {
        if secondary(ui, T::Cancel.s(lang)).clicked() {
            out.push(Action::CancelPairing);
        }
    });
}

/// "012345" → "012 345".
fn grouped(code: &str) -> String {
    let (a, b) = code.split_at(code.char_indices().nth(3).map_or(code.len(), |(i, _)| i));
    format!("{a} {b}")
}

fn show_code(ui: &mut Ui, m: &Model, lang: Lang, out: &mut Vec<Action>) {
    let Pairing::ShowingCode { code, name, notice } = &m.pairing else { return };
    step_header(ui, 3, T::StepCode.s(lang));
    ui.heading(fill(T::ShowCodeTitle.s(lang), name));
    ui.add_space(16.0);
    ui.vertical_centered(|ui| {
        ui.label(
            RichText::new(grouped(code))
                .font(FontId::new(44.0, FontFamily::Monospace))
                .extra_letter_spacing(6.0)
                .strong(),
        );
    });
    ui.add_space(12.0);
    ui.label(muted(ui, T::CodeSub.s(lang)));
    if let Some(n) = notice {
        ui.label(warn(ui, &fill(n.s(lang), name)));
    }
    buttons(ui, |ui| {
        if secondary(ui, T::Cancel.s(lang)).clicked() {
            out.push(Action::CancelPairing);
        }
    });
}

fn layout(ui: &mut Ui, m: &Model, lang: Lang, out: &mut Vec<Action>) {
    let Some(peer) = &m.peer else { return };
    step_header(ui, 4, T::TabLayout.s(lang));
    ui.heading(fill(T::LayoutTitle.s(lang), &peer.name));
    ui.add_space(8.0);
    let me = m.me.as_ref().map_or("", |(_, n)| n.as_str());
    ui.vertical_centered(|ui| {
        if let Some(edge) = layout_canvas(ui, me, &peer.name, peer.edge, true) {
            out.push(Action::SetEdge(edge));
        }
    });
    ui.label(muted(ui, &fill(T::LayoutSub.s(lang), &peer.name)));
    ui.label(muted(ui, T::DoneHint.s(lang)).small());
    buttons(ui, |ui| {
        if primary(ui, T::Done.s(lang)).clicked() {
            out.push(Action::FinishOnboarding);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::grouped;

    #[test]
    fn code_grouped_in_threes() {
        assert_eq!(grouped("012345"), "012 345");
    }
}

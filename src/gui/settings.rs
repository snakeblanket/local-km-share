//! The settings window: layout, keyboard and mouse, general, and troubleshooting tabs.

use super::i18n::{fill, Lang, T};
use super::model::{short_id, Action, Model, Screen, Tab};
use super::sys;
use super::theme::palette;
use super::tray::header_text;
use super::update::{CheckState, PkgState};
use super::widgets::{danger, layout_canvas, primary, secondary, toggle};
use crate::config::{Language, Prefs};
use crate::input::{Hotkey, MOD_ALT, MOD_CTRL, MOD_SHIFT};
use crate::keymap::{LangKey, MacMod, ModMap};
use crate::peer::HOTKEY_RECORDING_SECS;
use crate::protocol::Os;
use eframe::egui::{self, Align, Layout, RichText, ScrollArea, TextEdit, Ui};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

const SIDEBAR_WIDTH: f32 = 150.0;
const TABS: [(Tab, T); 4] = [
    (Tab::Layout, T::TabLayout),
    (Tab::Keyboard, T::TabKeyboard),
    (Tab::General, T::TabGeneral),
    (Tab::Troubleshoot, T::TabTrouble),
];

/// What the settings window keeps between frames. `reset` when the window opens.
#[derive(Default)]
pub struct SettingsUi {
    /// The device-name field; follows the saved name while not `editing`.
    name: String,
    editing: bool,
    /// Whether launch-at-login is on; read once per opening (`None`: not read yet).
    autostart: Option<bool>,
    autostart_error: Option<String>,
    /// The last [Set up firewall] result.
    firewall: Option<Result<(), String>>,
    /// A [Set up firewall] still running (waiting for UAC and netsh) on its own thread.
    firewall_job: Option<Receiver<Result<(), String>>>,
    /// [Restart engine] was clicked; taken by the shell.
    restart: bool,
    /// The edge margin while it is being dragged or typed; sent when that ends.
    inset: Option<i32>,
    /// [Check now] was clicked; taken by the shell.
    check_now: bool,
    /// [Update now] was clicked; taken by the shell.
    install_now: bool,
    /// Since when the switch hotkey is being recorded (`None`: not recording).
    recording: Option<Instant>,
    /// Why the last recorded key combination was refused.
    hotkey_error: Option<T>,
}

impl SettingsUi {
    /// Forgets cached state, so the next frame re-reads it (the window was just opened).
    pub fn reset(&mut self) {
        *self = SettingsUi::default();
    }

    /// Ends an edit of the name field once it no longer has focus (`focused` is false also
    /// when the field is not drawn: another tab, or the window closing). Returns the
    /// renamed prefs to send, if the typed name is non-empty and new; either way the field
    /// then follows the saved name again.
    fn end_edit(&mut self, p: &Prefs, focused: bool) -> Option<Prefs> {
        if !self.editing || focused {
            return None;
        }
        self.editing = false;
        rename_prefs(p, &self.name)
    }

    /// For the shell before the window hides: commits a name still being typed and an
    /// edge margin still being dragged.
    pub fn commit_pending(&mut self, m: &Model) -> Option<Action> {
        let p = self.end_edit(&m.prefs, false).unwrap_or_else(|| m.prefs.clone());
        let p = self.inset_edit(&p, self.shown_inset(&p), false).unwrap_or(p);
        (p != m.prefs).then_some(Action::SetPrefs(p))
    }

    /// The edge margin to draw: the one being dragged, else the saved one.
    fn shown_inset(&self, p: &Prefs) -> i32 {
        self.inset.unwrap_or(p.edge_inset)
    }

    /// The edge margin field showed `value`; `editing` while it is dragged or typed into.
    /// Returns the prefs to send once the edit ends with a new value (writing config.toml
    /// once instead of every frame of a drag).
    fn inset_edit(&mut self, p: &Prefs, value: i32, editing: bool) -> Option<Prefs> {
        if editing {
            self.inset = Some(value);
            return None;
        }
        self.inset = None;
        (value != p.edge_inset).then(|| Prefs { edge_inset: value, ..p.clone() })
    }

    /// Whether [Update now] was clicked since the last call.
    pub fn take_install_now(&mut self) -> bool {
        std::mem::take(&mut self.install_now)
    }

    /// Whether [Check now] was clicked since the last call.
    pub fn take_check_now(&mut self) -> bool {
        std::mem::take(&mut self.check_now)
    }

    /// Whether [Restart engine] was clicked since the last call.
    pub fn take_restart(&mut self) -> bool {
        std::mem::take(&mut self.restart)
    }
}

/// `p` with the device name set to `typed` trimmed; `None` when that is empty or unchanged.
fn rename_prefs(p: &Prefs, typed: &str) -> Option<Prefs> {
    let name = typed.trim();
    if name.is_empty() || name == p.device_name {
        return None;
    }
    Some(Prefs { device_name: name.to_string(), ..p.clone() })
}

/// The tab the settings open on: troubleshooting when something went wrong.
pub fn tab_for_open(m: &Model) -> Tab {
    if m.error.is_some() {
        Tab::Troubleshoot
    } else {
        Tab::Layout
    }
}

/// The log as copied by [Copy log].
fn log_text(m: &Model) -> String {
    m.log.iter().map(String::as_str).collect::<Vec<_>>().join("\n")
}

fn os_name(os: Os) -> &'static str {
    match os {
        Os::Windows => "Windows",
        Os::MacOS => "macOS",
    }
}

fn muted(ui: &Ui, text: &str) -> RichText {
    RichText::new(text).color(palette(ui.visuals().dark_mode).muted)
}

/// The "taking long to connect" hint, under the status on the layout and troubleshooting tabs.
fn slow_hint(ui: &mut Ui, m: &Model, lang: Lang) {
    if m.hint(Instant::now()) == Some(T::SlowConnecting) {
        let c = palette(ui.visuals().dark_mode);
        ui.label(RichText::new(T::SlowConnecting.s(lang)).small().color(c.warn));
    }
}

/// What keeps the engine from running through the service, if anything does.
fn service_note(ui: &mut Ui, m: &Model, lang: Lang) {
    let note = [(T::ServiceWaiting, &m.service_waiting), (T::ServiceFallback, &m.service_fallback)];
    let color = palette(ui.visuals().dark_mode).warn;
    for (text, why) in note {
        if let Some(why) = why {
            ui.label(RichText::new(fill(text.s(lang), why)).small().color(color));
        }
    }
}

/// Draws the settings window (sidebar of tabs, the active tab on the right); returns what the user did.
pub fn show(ui: &mut Ui, m: &Model, lang: Lang, st: &mut SettingsUi) -> Vec<Action> {
    let mut out = Vec::new();
    let Screen::Settings(tab) = m.screen else { return out };
    // A field that is not drawn never reports the end of its edit: commit it now.
    if tab != Tab::General {
        out.extend(st.end_edit(&m.prefs, false).map(Action::SetPrefs));
    }
    if tab != Tab::Keyboard {
        let p = &m.prefs;
        out.extend(st.inset_edit(p, st.shown_inset(p), false).map(Action::SetPrefs));
    }
    let height = ui.available_height();
    ui.horizontal_top(|ui| {
        ui.allocate_ui_with_layout(egui::vec2(SIDEBAR_WIDTH, height), Layout::top_down(Align::Min), |ui| {
            ui.set_width(SIDEBAR_WIDTH);
            sidebar(ui, height, tab, lang, &mut out);
        });
        ui.separator();
        ui.vertical(|ui| {
            ui.set_min_height(height);
            match tab {
                Tab::Layout => layout(ui, m, lang, &mut out),
                Tab::Keyboard => keyboard(ui, m, lang, st, &mut out),
                Tab::General => general(ui, m, lang, st, &mut out),
                Tab::Troubleshoot => troubleshoot(ui, m, lang, st),
            }
        });
    });
    out
}

fn sidebar(ui: &mut Ui, height: f32, active: Tab, lang: Lang, out: &mut Vec<Action>) {
    let c = palette(ui.visuals().dark_mode);
    let margin = 6.0;
    egui::Frame::NONE.fill(c.card).corner_radius(8).inner_margin(margin).show(ui, |ui| {
        ui.set_min_size(egui::vec2(SIDEBAR_WIDTH, height) - egui::Vec2::splat(2.0 * margin));
        for (tab, label) in TABS {
            let text = RichText::new(label.s(lang));
            let text = if tab == active { text.color(c.accent).strong() } else { text };
            let size = egui::vec2(SIDEBAR_WIDTH - 2.0 * margin, 30.0);
            let button = egui::Button::new(text).frame(false).min_size(size);
            if ui.add(button).clicked() && tab != active {
                out.push(Action::OpenSettings(tab));
            }
        }
    });
}

fn layout(ui: &mut Ui, m: &Model, lang: Lang, out: &mut Vec<Action>) {
    ui.heading(T::TabLayout.s(lang));
    ui.add_space(8.0);
    let Some(peer) = &m.peer else {
        ui.label(muted(ui, T::StSearching.s(lang)));
        ui.add_space(8.0);
        if primary(ui, T::NewDevice.s(lang)).clicked() {
            out.push(Action::NewDevice);
        }
        return;
    };
    let me = m.me.as_ref().map_or(m.prefs.device_name.as_str(), |(_, n)| n.as_str());
    ui.vertical_centered(|ui| {
        if let Some(edge) = layout_canvas(ui, me, &peer.name, peer.edge, true) {
            out.push(Action::SetEdge(edge));
        }
    });
    ui.add_space(4.0);
    ui.label(muted(ui, &format!("{} · {} · ID {}", peer.name, os_name(peer.os), short_id(&peer.id))));
    ui.label(header_text(m, lang));
    slow_hint(ui, m, lang);
    ui.add_space(12.0);
    ui.horizontal(|ui| {
        if secondary(ui, T::OtherDevice.s(lang)).clicked() {
            out.push(Action::NewDevice);
        }
        if danger(ui, T::Unpair.s(lang)).clicked() {
            out.push(Action::AskUnpair);
        }
    });
}

fn keyboard(ui: &mut Ui, m: &Model, lang: Lang, st: &mut SettingsUi, out: &mut Vec<Action>) {
    let mut p = m.prefs.clone();
    ScrollArea::vertical().show(ui, |ui| {
        ui.heading(T::ModKeys.s(lang));
        ui.label(muted(ui, T::ModKeysSub.s(lang)));
        ui.add_space(4.0);
        egui::Grid::new("keymap").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
            let k = &mut p.keymap;
            for (id, side, key, slot) in [
                ("lctrl", T::ModLeft, "Ctrl", &mut k.lctrl),
                ("rctrl", T::ModRight, "Ctrl", &mut k.rctrl),
                ("lalt", T::ModLeft, "Alt", &mut k.lalt),
                ("ralt", T::ModRight, "Alt", &mut k.ralt),
                ("lwin", T::ModLeft, "Win", &mut k.lwin),
                ("rwin", T::ModRight, "Win", &mut k.rwin),
            ] {
                ui.label(format!("{} → Mac", fill(side.s(lang), key)));
                egui::ComboBox::from_id_salt(id).selected_text(slot.name()).show_ui(ui, |ui| {
                    for mm in MacMod::ALL {
                        ui.selectable_value(slot, mm, mm.name());
                    }
                });
                ui.end_row();
            }
            ui.label(format!("{} → Mac", T::HangulKey.s(lang)));
            egui::ComboBox::from_id_salt("hangul").selected_text(k.hangul.name()).show_ui(ui, |ui| {
                for l in LangKey::ALL {
                    ui.selectable_value(&mut k.hangul, l, l.name());
                }
            });
            ui.end_row();
        });
        if secondary(ui, T::ResetDefaults.s(lang)).clicked() {
            p.keymap = ModMap::default();
        }

        ui.add_space(12.0);
        egui::Grid::new("mouse").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
            ui.label(T::InvertScroll.s(lang));
            ui.horizontal(|ui| {
                toggle(ui, &mut p.invert_scroll_x);
                ui.label(T::ScrollHorizontal.s(lang));
                ui.add_space(8.0);
                toggle(ui, &mut p.invert_scroll_y);
                ui.label(T::ScrollVertical.s(lang));
            });
            ui.end_row();
            ui.label(T::EdgeInset.s(lang));
            let mut inset = st.shown_inset(&m.prefs);
            let r = ui.add(egui::DragValue::new(&mut inset).range(2..=200));
            if let Some(q) = st.inset_edit(&m.prefs, inset, r.dragged() || r.has_focus()) {
                p.edge_inset = q.edge_inset;
            }
            ui.end_row();
        });
    });
    if p != m.prefs {
        out.push(Action::SetPrefs(p));
    }
}

/// What the key presses of one frame say while a switch hotkey is being recorded.
#[derive(Debug, PartialEq)]
enum Captured {
    Nothing,
    Cancel,
    Refused(T),
    Got(Hotkey),
}

/// The egui key as the Windows virtual-key code the engine matches on, for the keys a hotkey
/// may use (`a`-`z`, `0`-`9`, `f1`-`f12`).
fn vk_of(key: egui::Key) -> Option<u16> {
    Hotkey::parse(&format!("ctrl+{}", key.name())).map(|h| h.vk)
}

/// Reads the first key press of this frame as a hotkey: Esc alone cancels; Ctrl, Alt and/or
/// Shift (never the Mac Command key) plus a letter, digit or F1 to F12 is a hotkey.
fn capture(events: &[egui::Event]) -> Captured {
    for e in events {
        let egui::Event::Key { key, pressed: true, repeat: false, modifiers, .. } = e else { continue };
        let mut mods = 0;
        for (on, bit) in [(modifiers.ctrl, MOD_CTRL), (modifiers.alt, MOD_ALT), (modifiers.shift, MOD_SHIFT)] {
            if on {
                mods |= bit;
            }
        }
        if *key == egui::Key::Escape && mods == 0 && !modifiers.mac_cmd {
            return Captured::Cancel;
        }
        if mods == 0 || modifiers.mac_cmd {
            return Captured::Refused(T::HotkeyNeedsModifier);
        }
        return match vk_of(*key) {
            Some(vk) => Captured::Got(Hotkey { mods, vk }),
            None => Captured::Refused(T::HotkeyBadKey),
        };
    }
    Captured::Nothing
}

fn general(ui: &mut Ui, m: &Model, lang: Lang, st: &mut SettingsUi, out: &mut Vec<Action>) {
    let c = palette(ui.visuals().dark_mode);
    let autostart = *st.autostart.get_or_insert_with(sys::autostart_enabled);
    let mut p = m.prefs.clone();
    if let Some(since) = st.recording {
        ui.ctx().request_repaint_after(Duration::from_secs(1));
        let timed_out = since.elapsed() >= Duration::from_secs(HOTKEY_RECORDING_SECS);
        match if timed_out { Captured::Cancel } else { ui.input(|i| capture(&i.events)) } {
            Captured::Nothing => {}
            Captured::Refused(why) => st.hotkey_error = Some(why),
            Captured::Cancel => {
                st.recording = None;
                out.push(Action::RecordHotkey(false));
            }
            Captured::Got(h) => {
                st.recording = None;
                st.hotkey_error = None;
                p.switch_hotkey = Some(h);
                out.push(Action::RecordHotkey(false));
            }
        }
    }
    ui.heading(T::TabGeneral.s(lang));
    ui.add_space(8.0);
    egui::Grid::new("general").num_columns(2).spacing([12.0, 10.0]).show(ui, |ui| {
        ui.label(T::DeviceName.s(lang));
        if !st.editing {
            st.name.clone_from(&m.prefs.device_name);
        }
        let r = ui.add(TextEdit::singleline(&mut st.name).desired_width(200.0));
        if r.has_focus() {
            st.editing = true;
        }
        // Enter or focus loss; an empty or unchanged name is dropped and the field reverts.
        if let Some(renamed) = st.end_edit(&m.prefs, r.has_focus()) {
            p = renamed;
        }
        ui.end_row();

        ui.label(T::LaunchAtLogin.s(lang));
        ui.vertical(|ui| {
            let mut on = autostart;
            if toggle(ui, &mut on).changed() {
                match sys::set_autostart(on) {
                    Ok(()) => {
                        st.autostart = Some(on);
                        st.autostart_error = None;
                    }
                    Err(e) => st.autostart_error = Some(format!("{e:#}")),
                }
            }
            if let Some(e) = &st.autostart_error {
                ui.label(RichText::new(e).small().color(c.danger));
            }
        });
        ui.end_row();

        ui.label(T::Language.s(lang));
        let name = |l: Language| match l {
            Language::System => T::LangSystem.s(lang),
            Language::Ko => "한국어",
            Language::En => "English",
        };
        egui::ComboBox::from_id_salt("language").selected_text(name(p.language)).show_ui(ui, |ui| {
            for l in [Language::System, Language::Ko, Language::En] {
                ui.selectable_value(&mut p.language, l, name(l));
            }
        });
        ui.end_row();

        ui.label(T::MenuClipboard.s(lang));
        toggle(ui, &mut p.clipboard);
        ui.end_row();

        if cfg!(windows) {
            ui.label(T::ServiceMode.s(lang));
            ui.vertical(|ui| {
                toggle(ui, &mut p.service_mode);
                service_note(ui, m, lang);
            });
            ui.end_row();
        }

        ui.label(T::CheckUpdates.s(lang));
        ui.horizontal(|ui| {
            toggle(ui, &mut p.check_updates);
            let checking = m.update_check == CheckState::Checking;
            let can = p.check_updates && !checking;
            if ui.add_enabled(can, egui::Button::new(T::CheckNow.s(lang))).clicked() {
                st.check_now = true;
            }
            match m.update_check {
                CheckState::Idle => {}
                CheckState::Checking => {
                    ui.label(muted(ui, T::CheckingUpdate.s(lang)));
                }
                CheckState::Current => {
                    ui.label(RichText::new(fill(T::UpToDate.s(lang), env!("CARGO_PKG_VERSION"))).color(c.ok));
                }
                CheckState::Failed => {
                    ui.label(RichText::new(T::CheckFailed.s(lang)).color(c.warn));
                }
            }
        });
        ui.end_row();

        ui.label(T::EdgeCrossing.s(lang));
        toggle(ui, &mut p.edge_crossing);
        ui.end_row();

        ui.label(T::SwitchHotkey.s(lang));
        ui.horizontal(|ui| {
            if st.recording.is_some() {
                ui.label(RichText::new(T::HotkeyPress.s(lang)).color(c.accent));
                if secondary(ui, T::HotkeyCancel.s(lang)).clicked() {
                    st.recording = None;
                    out.push(Action::RecordHotkey(false));
                }
            } else {
                let text = match p.switch_hotkey {
                    Some(h) => h.label(cfg!(target_os = "macos")),
                    None => T::HotkeyOff.s(lang).to_string(),
                };
                if secondary(ui, &text).clicked() {
                    st.recording = Some(Instant::now());
                    st.hotkey_error = None;
                    out.push(Action::RecordHotkey(true));
                }
                if p.switch_hotkey.is_some() && secondary(ui, T::HotkeyTurnOff.s(lang)).clicked() {
                    p.switch_hotkey = None;
                }
                if p.switch_hotkey != Some(Hotkey::SWITCH) && secondary(ui, T::HotkeyDefault.s(lang)).clicked() {
                    p.switch_hotkey = Some(Hotkey::SWITCH);
                }
            }
        });
        ui.end_row();
    });
    if let (Some(why), true) = (st.hotkey_error, st.recording.is_some()) {
        ui.label(RichText::new(why.s(lang)).small().color(c.danger));
    }
    if !p.edge_crossing {
        ui.label(RichText::new(T::EdgeCrossingHint.s(lang)).small().color(ui.visuals().weak_text_color()));
    }
    if let Some(u) = &m.update {
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new(fill(T::UpdateAvailable.s(lang), &u.version)).color(c.ok));
            match m.update_pkg {
                PkgState::Ready => {
                    if primary(ui, T::UpdateNow.s(lang)).clicked() {
                        st.install_now = true;
                    }
                }
                PkgState::Installing => {
                    ui.label(muted(ui, T::UpdateInstalling.s(lang)));
                }
                PkgState::Downloading => {
                    ui.label(muted(ui, T::UpdateDownloading.s(lang)));
                }
                PkgState::None => {
                    if primary(ui, T::Download.s(lang)).clicked() {
                        sys::open_url(&u.url);
                    }
                }
            }
        });
    }
    if p != m.prefs {
        out.push(Action::SetPrefs(p));
    }
}

fn troubleshoot(ui: &mut Ui, m: &Model, lang: Lang, st: &mut SettingsUi) {
    let c = palette(ui.visuals().dark_mode);
    ui.heading(T::TabTrouble.s(lang));
    ui.add_space(4.0);
    ui.label(header_text(m, lang));
    slow_hint(ui, m, lang);
    service_note(ui, m, lang);
    if let Some((id, _)) = &m.me {
        ui.horizontal(|ui| {
            ui.label(muted(ui, T::DeviceId.s(lang)));
            ui.add(egui::Label::new(RichText::new(id).monospace()).selectable(true));
        });
    }
    if let Some(e) = &m.error {
        ui.label(RichText::new(e).color(c.danger));
    }
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        if secondary(ui, T::LogCopy.s(lang)).clicked() {
            sys::copy_to_clipboard(&log_text(m));
        }
        if secondary(ui, T::RestartEngine.s(lang)).clicked() {
            st.restart = true;
        }
        let fixing = st.firewall_job.is_some();
        if cfg!(windows) && ui.add_enabled_ui(!fixing, |ui| secondary(ui, T::FirewallFix.s(lang))).inner.clicked() {
            let (tx, rx) = mpsc::channel();
            let ctx = ui.ctx().clone();
            std::thread::spawn(move || {
                let _ = tx.send(sys::fix_firewall().map_err(|e| format!("{e:#}")));
                ctx.request_repaint();
            });
            st.firewall = None;
            st.firewall_job = Some(rx);
        }
        if cfg!(target_os = "macos") && secondary(ui, T::OpenPermissions.s(lang)).clicked() {
            crate::platform::open_permission_settings(crate::platform::Perm::Accessibility);
        }
    });
    if let Some(rx) = &st.firewall_job {
        match rx.try_recv() {
            Ok(r) => {
                st.firewall = Some(r);
                st.firewall_job = None;
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                st.firewall = Some(Err("firewall command ended without a result".into()));
                st.firewall_job = None;
            }
        }
    }
    match &st.firewall {
        Some(Ok(())) => {
            ui.label(RichText::new(T::FirewallDone.s(lang)).color(c.ok));
        }
        Some(Err(e)) => {
            ui.label(RichText::new(T::FirewallFailed.s(lang)).color(c.danger)).on_hover_text(e);
        }
        None => {}
    }
    ui.add_space(4.0);
    egui::Frame::NONE.fill(c.card).corner_radius(6).inner_margin(8).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
            for line in &m.log {
                ui.label(RichText::new(line).monospace().small());
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Prefs, Settings};
    use crate::gui::model::{Action, Model, Screen, Tab};

    fn prefs() -> Prefs {
        let mut p = Prefs::of(&Settings::default());
        p.device_name = "맥북".into();
        p
    }

    fn key(key: egui::Key, ctrl: bool, alt: bool, shift: bool, mac_cmd: bool) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers { alt, ctrl, shift, mac_cmd, command: ctrl },
        }
    }

    #[test]
    fn egui_keys_map_to_hotkey_keys() {
        assert_eq!(vk_of(egui::Key::K), Some(0x4B));
        assert_eq!(vk_of(egui::Key::Num5), Some(0x35));
        assert_eq!(vk_of(egui::Key::F9), Some(0x78));
        for k in [egui::Key::Space, egui::Key::Escape, egui::Key::ArrowLeft, egui::Key::F13, egui::Key::Tab] {
            assert_eq!(vk_of(k), None, "{k:?}");
        }
    }

    #[test]
    fn recording_takes_a_chord_and_refuses_the_rest() {
        let k = egui::Key::K;
        assert_eq!(capture(&[]), Captured::Nothing);
        assert_eq!(capture(&[key(k, true, true, false, false)]), Captured::Got(Hotkey::SWITCH));
        assert_eq!(
            capture(&[key(egui::Key::F9, false, true, true, false)]),
            Captured::Got(Hotkey { mods: MOD_ALT | MOD_SHIFT, vk: 0x78 })
        );
        assert_eq!(capture(&[key(egui::Key::Escape, false, false, false, false)]), Captured::Cancel);
        assert_eq!(capture(&[key(k, false, false, false, false)]), Captured::Refused(T::HotkeyNeedsModifier));
        assert_eq!(capture(&[key(k, false, false, false, true)]), Captured::Refused(T::HotkeyNeedsModifier));
        assert_eq!(capture(&[key(k, true, false, false, true)]), Captured::Refused(T::HotkeyNeedsModifier));
        assert_eq!(capture(&[key(egui::Key::Space, true, true, false, false)]), Captured::Refused(T::HotkeyBadKey));
        // Ctrl+Esc is not a cancel.
        assert_eq!(capture(&[key(egui::Key::Escape, true, false, false, false)]), Captured::Refused(T::HotkeyBadKey));
    }

    #[test]
    fn rename_trims_and_rejects_empty_or_unchanged() {
        let p = prefs();
        let r = rename_prefs(&p, "  거실 맥북 ").expect("renamed");
        assert_eq!(r.device_name, "거실 맥북");
        assert_eq!(Prefs { device_name: p.device_name.clone(), ..r }, p, "only the name changes");
        assert_eq!(rename_prefs(&p, "   "), None);
        assert_eq!(rename_prefs(&p, &p.device_name), None);
        assert_eq!(rename_prefs(&p, " 맥북 "), None, "unchanged after trimming");
    }

    /// The no-engine path: what the General tab produces lands in config.toml, peer kept.
    #[test]
    fn rename_and_clipboard_written_to_config() {
        use crate::config::PeerRecord;
        use crate::input::Edge;
        use crate::protocol::Os;
        let dir = std::env::temp_dir().join(format!("lkvm-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let peer = PeerRecord {
            id: "0123456789abcdef".into(),
            name: "회사 PC".into(),
            os: Os::Windows,
            public_key: [7; 32],
            edge: Edge::Right,
            last_addr: None,
            layout_dirty: false,
        };
        Settings { device_name: "맥북".into(), clipboard: true, peer: Some(peer.clone()), ..Settings::default() }
            .save(&path)
            .unwrap();

        let loaded = Prefs::of(&Settings::load(&path).unwrap());
        let mut p = rename_prefs(&loaded, " 거실 맥북 ").unwrap();
        p.clipboard = false;
        crate::gui::write_prefs(&path, &p).unwrap();

        let s = Settings::load(&path).unwrap();
        assert_eq!(s.device_name, "거실 맥북");
        assert!(!s.clipboard);
        assert_eq!(s.peer, Some(peer));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("device_name = \"거실 맥북\""), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn log_copied_one_line_each() {
        let mut m = Model::new(prefs(), None, true);
        assert_eq!(log_text(&m), "");
        m.push_log("a".into());
        m.push_log("b".into());
        assert_eq!(log_text(&m), "a\nb");
    }

    #[test]
    fn name_edit_committed_when_focus_leaves() {
        let p = prefs();
        let mut st = SettingsUi { name: " 거실 맥북 ".into(), editing: true, ..SettingsUi::default() };
        assert_eq!(st.end_edit(&p, true), None, "still typing");
        assert!(st.editing);
        let r = st.end_edit(&p, false).expect("committed");
        assert_eq!(r.device_name, "거실 맥북");
        assert!(!st.editing, "the field follows the saved name again");
        assert_eq!(st.end_edit(&p, false), None, "committed once");
    }

    #[test]
    fn empty_name_edit_ends_without_rename() {
        let p = prefs();
        let mut st = SettingsUi { name: "  ".into(), editing: true, ..SettingsUi::default() };
        assert_eq!(st.end_edit(&p, false), None);
        assert!(!st.editing);
    }

    #[test]
    fn name_committed_on_tab_change_and_close() {
        let mut m = Model::new(prefs(), None, true);
        m.screen = Screen::Settings(Tab::General);
        let mut st = SettingsUi { name: "새 이름".into(), editing: true, ..SettingsUi::default() };
        match st.commit_pending(&m) {
            Some(Action::SetPrefs(p)) => assert_eq!(p.device_name, "새 이름"),
            other => panic!("{other:?}"),
        }
        assert!(st.commit_pending(&m).is_none());
        let mut idle = SettingsUi::default();
        assert!(idle.commit_pending(&m).is_none(), "nothing typed: nothing sent");
    }

    #[test]
    fn opens_on_troubleshooting_when_there_is_an_error() {
        let mut m = Model::new(prefs(), None, true);
        assert_eq!(tab_for_open(&m), Tab::Layout);
        m.error = Some("boom".into());
        assert_eq!(tab_for_open(&m), Tab::Troubleshoot);
    }

    /// M-5: dragging the edge margin sends nothing until the drag (or typing) ends, then once.
    #[test]
    fn inset_sent_once_when_drag_ends() {
        let p = prefs();
        let mut st = SettingsUi::default();
        assert_eq!(st.inset_edit(&p, 20, true), None, "dragging");
        assert_eq!(st.inset_edit(&p, 40, true), None, "dragging");
        assert_eq!(st.shown_inset(&p), 40, "the field shows the dragged value");
        assert_eq!(st.inset_edit(&p, 40, false).map(|q| q.edge_inset), Some(40), "released");
        assert_eq!(st.shown_inset(&p), p.edge_inset, "follows the saved value again");
        assert_eq!(st.inset_edit(&p, p.edge_inset, false), None, "unchanged");
        // A drag cut short by a tab change or the window closing is still committed.
        let mut m = Model::new(p.clone(), None, true);
        m.screen = Screen::Settings(Tab::Keyboard);
        assert_eq!(st.inset_edit(&p, 77, true), None);
        match st.commit_pending(&m) {
            Some(Action::SetPrefs(q)) => assert_eq!(q.edge_inset, 77),
            other => panic!("{other:?}"),
        }
        assert!(st.commit_pending(&m).is_none());
    }
}

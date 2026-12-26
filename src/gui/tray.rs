//! Menu-bar (macOS) / notification-area (Windows) icon and its menu.

use super::i18n::{fill, Lang, T};
use super::model::Model;
use crate::ipc::State;
use anyhow::Result;
use eframe::egui;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::Instant;
use tray_icon::menu::{CheckMenuItem, IsMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TrayIconKind {
    Connected,
    Connecting,
    Paused,
    Attention,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum TrayItem {
    /// Disabled first line: "{peer} · {status}".
    Header(String),
    Repair,
    Sharing(bool),
    Clipboard(bool),
    /// "Send files…"; the flag is whether it can be used now.
    SendFile(bool),
    /// "Send folder…"; the flag is whether it can be used now.
    SendFolder(bool),
    /// "Send Ctrl+Alt+Del to the other computer": shown only while a Windows peer is reachable.
    SecureAttention,
    /// "Cancel transfer": shown only while a batch of files is moving.
    CancelTransfer,
    /// A disabled line about a file being sent or received.
    Transfer(String),
    /// "Show received file": opens the folder of the last received file.
    ShowReceived,
    /// "Update available: {version}…": opens the release page.
    Update(String),
    /// "Update and restart: {version}…": installs the downloaded, verified package.
    Install(String),
    Settings,
    Quit,
    Separator,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct TrayView {
    pub icon: TrayIconKind,
    pub tooltip: String,
    pub items: Vec<TrayItem>,
}

/// The status line: "{peer} · {status}", or "no device connected". Also shown in the
/// settings' troubleshooting tab.
pub fn header_text(m: &Model, lang: Lang) -> String {
    let repair = m.needs_repair();
    match &m.peer {
        None => T::StSearching.s(lang).to_string(),
        Some(p) => {
            let status = if !m.engine_running {
                T::StStopped
            } else if repair {
                T::StNeedsRepair
            } else {
                match m.state {
                    None | Some(State::Searching | State::Connecting) => T::StConnecting,
                    Some(State::Connected) => T::StConnected,
                    Some(State::Forwarding) => T::StForwarding,
                    Some(State::Controlled) => T::StControlled,
                    Some(State::Paused) => T::StPaused,
                    Some(State::NeedsRepair) => T::StNeedsRepair,
                }
            };
            format!("{} · {}", p.name, fill(status.s(lang), &p.name))
        }
    }
}

/// What the tray shows for `m`.
pub fn tray_view(m: &Model, lang: Lang, now: Instant) -> TrayView {
    let repair = m.needs_repair();
    let mut items = Vec::new();
    let header = header_text(m, lang);
    items.push(TrayItem::Header(header.clone()));
    items.extend(m.file_lines(lang, now).into_iter().map(TrayItem::Transfer));
    if repair {
        items.push(TrayItem::Repair);
    }
    if m.peer.is_some() {
        items.push(TrayItem::Sharing(m.sharing));
        items.push(TrayItem::Clipboard(m.prefs.clipboard));
        items.push(TrayItem::SendFile(m.can_send_file()));
        items.push(TrayItem::SendFolder(m.can_send_file()));
    }
    if m.can_send_secure_attention() {
        items.push(TrayItem::SecureAttention);
    }
    if m.can_cancel_files() {
        items.push(TrayItem::CancelTransfer);
    }
    if m.last_received.is_some() {
        items.push(TrayItem::ShowReceived);
    }
    if let Some(u) = &m.update {
        let ready = m.update_pkg == crate::gui::update::PkgState::Ready;
        items.push(if ready { TrayItem::Install(u.version.clone()) } else { TrayItem::Update(u.version.clone()) });
    }
    items.push(TrayItem::Settings);
    items.push(TrayItem::Separator);
    items.push(TrayItem::Quit);

    let icon = if repair || !m.engine_running || m.error.is_some() {
        TrayIconKind::Attention
    } else {
        match m.state {
            Some(State::Paused) => TrayIconKind::Paused,
            Some(State::Connected | State::Forwarding | State::Controlled) => TrayIconKind::Connected,
            _ => TrayIconKind::Connecting,
        }
    };
    let mut tooltip = format!("Local KVM · {header}");
    if m.hint(now) == Some(T::SlowConnecting) {
        tooltip.push('\n');
        tooltip.push_str(T::SlowConnecting.s(lang));
    }
    TrayView { icon, tooltip, items }
}

#[cfg(target_os = "macos")]
fn icon_image(kind: TrayIconKind) -> Icon {
    let rgba: &[u8] = match kind {
        TrayIconKind::Connected => include_bytes!("../../assets/icons/tray-mac-connected.rgba"),
        TrayIconKind::Connecting => include_bytes!("../../assets/icons/tray-mac-connecting.rgba"),
        TrayIconKind::Paused => include_bytes!("../../assets/icons/tray-mac-paused.rgba"),
        TrayIconKind::Attention => include_bytes!("../../assets/icons/tray-mac-attention.rgba"),
    };
    Icon::from_rgba(rgba.to_vec(), 44, 44).expect("44x44 RGBA icon")
}

#[cfg(not(target_os = "macos"))]
fn icon_image(kind: TrayIconKind) -> Icon {
    let rgba: &[u8] = match kind {
        TrayIconKind::Connected => include_bytes!("../../assets/icons/tray-win-connected.rgba"),
        TrayIconKind::Connecting => include_bytes!("../../assets/icons/tray-win-connecting.rgba"),
        TrayIconKind::Paused => include_bytes!("../../assets/icons/tray-win-paused.rgba"),
        TrayIconKind::Attention => include_bytes!("../../assets/icons/tray-win-attention.rgba"),
    };
    Icon::from_rgba(rgba.to_vec(), 32, 32).expect("32x32 RGBA icon")
}

const ID_HEADER: &str = "header";
const ID_REPAIR: &str = "repair";
const ID_SHARING: &str = "sharing";
const ID_CLIPBOARD: &str = "clipboard";
const ID_SEND_FILE: &str = "send-file";
const ID_SEND_FOLDER: &str = "send-folder";
const ID_SECURE_ATTENTION: &str = "secure-attention";
const ID_CANCEL_TRANSFER: &str = "cancel-transfer";
const ID_TRANSFER: &str = "transfer";
const ID_SHOW_RECEIVED: &str = "show-received";
const ID_UPDATE: &str = "update";
const ID_INSTALL: &str = "install";
const ID_SETTINGS: &str = "settings";
const ID_QUIT: &str = "quit";

fn build_menu(items: &[TrayItem], lang: Lang) -> Menu {
    let menu = Menu::new();
    for item in items {
        let entry: Box<dyn IsMenuItem> = match item {
            TrayItem::Header(text) => Box::new(MenuItem::with_id(ID_HEADER, text, false, None)),
            TrayItem::Repair => Box::new(MenuItem::with_id(ID_REPAIR, T::Repair.s(lang), true, None)),
            TrayItem::Sharing(on) => {
                Box::new(CheckMenuItem::with_id(ID_SHARING, T::MenuSharing.s(lang), true, *on, None))
            }
            TrayItem::Clipboard(on) => {
                Box::new(CheckMenuItem::with_id(ID_CLIPBOARD, T::MenuClipboard.s(lang), true, *on, None))
            }
            TrayItem::SendFile(on) => Box::new(MenuItem::with_id(ID_SEND_FILE, T::MenuSendFile.s(lang), *on, None)),
            TrayItem::SendFolder(on) => {
                Box::new(MenuItem::with_id(ID_SEND_FOLDER, T::MenuSendFolder.s(lang), *on, None))
            }
            TrayItem::SecureAttention => {
                Box::new(MenuItem::with_id(ID_SECURE_ATTENTION, T::MenuSecureAttention.s(lang), true, None))
            }
            TrayItem::CancelTransfer => {
                Box::new(MenuItem::with_id(ID_CANCEL_TRANSFER, T::MenuCancelTransfer.s(lang), true, None))
            }
            TrayItem::Transfer(text) => Box::new(MenuItem::with_id(ID_TRANSFER, text, false, None)),
            TrayItem::ShowReceived => {
                Box::new(MenuItem::with_id(ID_SHOW_RECEIVED, T::MenuShowReceived.s(lang), true, None))
            }
            TrayItem::Update(version) => {
                Box::new(MenuItem::with_id(ID_UPDATE, fill(T::MenuUpdate.s(lang), version), true, None))
            }
            TrayItem::Install(version) => {
                Box::new(MenuItem::with_id(ID_INSTALL, fill(T::MenuInstall.s(lang), version), true, None))
            }
            TrayItem::Settings => Box::new(MenuItem::with_id(ID_SETTINGS, T::MenuSettings.s(lang), true, None)),
            TrayItem::Quit => Box::new(MenuItem::with_id(ID_QUIT, T::MenuQuit.s(lang), true, None)),
            TrayItem::Separator => Box::new(PredefinedMenuItem::separator()),
        };
        if let Err(e) = menu.append(entry.as_ref()) {
            log::warn!("tray menu: {e}");
        }
    }
    menu
}

/// The live tray icon. Rebuilds the menu only when the items (or language) change and
/// swaps the image only when the icon kind changes.
pub struct Tray {
    icon: TrayIcon,
    view: TrayView,
    lang: Lang,
    events: Receiver<MenuEvent>,
}

impl Tray {
    /// Creates the icon showing `v`; menu clicks repaint `ctx` so `events` is polled promptly.
    pub fn new(ctx: &egui::Context, v: &TrayView, lang: Lang) -> Result<Tray> {
        let builder = TrayIconBuilder::new()
            .with_menu(Box::new(build_menu(&v.items, lang)))
            .with_tooltip(&v.tooltip)
            .with_menu_on_left_click(true);
        // A template image: macOS recolours it for light and dark menu bars.
        #[cfg(target_os = "macos")]
        let builder = builder.with_icon_templated(icon_image(v.icon));
        #[cfg(not(target_os = "macos"))]
        let builder = builder.with_icon(icon_image(v.icon));
        let icon = builder.build()?;

        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        MenuEvent::set_event_handler(Some(Arc::new(move |ev: MenuEvent| {
            let _ = tx.send(ev);
            ctx.request_repaint();
        })));
        Ok(Tray { icon, view: v.clone(), lang, events: rx })
    }

    pub fn update(&mut self, v: &TrayView, lang: Lang) {
        if v.items != self.view.items || lang != self.lang {
            self.icon.set_menu(Some(Box::new(build_menu(&v.items, lang))));
        }
        if v.icon != self.view.icon {
            #[cfg(target_os = "macos")]
            let r = self.icon.set_icon_templated(Some(icon_image(v.icon)));
            #[cfg(not(target_os = "macos"))]
            let r = self.icon.set_icon(Some(icon_image(v.icon)));
            if let Err(e) = r {
                log::warn!("tray icon: {e}");
            }
        }
        if v.tooltip != self.view.tooltip {
            let _ = self.icon.set_tooltip(Some(&v.tooltip));
        }
        self.view = v.clone();
        self.lang = lang;
    }

    /// Items clicked since the last call. Check items carry the value they were switched
    /// to (the opposite of what was shown). The disabled header is never reported.
    pub fn events(&mut self) -> Vec<TrayItem> {
        let mut out = Vec::new();
        for ev in self.events.try_iter() {
            let item = match ev.id.as_ref() {
                ID_REPAIR => TrayItem::Repair,
                ID_SETTINGS => TrayItem::Settings,
                ID_SHOW_RECEIVED => TrayItem::ShowReceived,
                ID_SEND_FILE => {
                    // Only a shown, enabled item counts (a disabled one sends no event anyway).
                    if !self.view.items.contains(&TrayItem::SendFile(true)) {
                        continue;
                    }
                    TrayItem::SendFile(true)
                }
                ID_SEND_FOLDER => {
                    if !self.view.items.contains(&TrayItem::SendFolder(true)) {
                        continue;
                    }
                    TrayItem::SendFolder(true)
                }
                ID_SECURE_ATTENTION => {
                    if !self.view.items.contains(&TrayItem::SecureAttention) {
                        continue;
                    }
                    TrayItem::SecureAttention
                }
                ID_CANCEL_TRANSFER => {
                    if !self.view.items.contains(&TrayItem::CancelTransfer) {
                        continue;
                    }
                    TrayItem::CancelTransfer
                }
                ID_UPDATE => {
                    let shown = self.view.items.iter().find_map(|i| match i {
                        TrayItem::Update(v) => Some(v.clone()),
                        _ => None,
                    });
                    let Some(v) = shown else { continue };
                    TrayItem::Update(v)
                }
                ID_INSTALL => {
                    let shown = self.view.items.iter().find_map(|i| match i {
                        TrayItem::Install(v) => Some(v.clone()),
                        _ => None,
                    });
                    let Some(v) = shown else { continue };
                    TrayItem::Install(v)
                }
                ID_QUIT => TrayItem::Quit,
                ID_SHARING | ID_CLIPBOARD => {
                    let shown = self.view.items.iter().find_map(|i| match (i, ev.id.as_ref()) {
                        (TrayItem::Sharing(on), ID_SHARING) | (TrayItem::Clipboard(on), ID_CLIPBOARD) => Some(*on),
                        _ => None,
                    });
                    let Some(on) = shown else { continue };
                    // The native check mark already flipped; force a rebuild next `update` so
                    // it matches the model even if the click changes nothing.
                    self.view.items.clear();
                    if ev.id.as_ref() == ID_SHARING {
                        TrayItem::Sharing(!on)
                    } else {
                        TrayItem::Clipboard(!on)
                    }
                }
                _ => continue,
            };
            out.push(item);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Prefs, Settings};
    use crate::gui::i18n::Lang::Ko;
    use crate::gui::model::{Action, Model};
    use crate::input::Edge;
    use crate::ipc::{Event, PeerSummary, State};
    use crate::protocol::Os;
    use std::time::Instant;

    fn prefs() -> Prefs {
        Prefs::of(&Settings::default())
    }
    fn running(peer: Option<PeerSummary>) -> Model {
        let mut m = Model::new(prefs(), peer, true);
        m.act(Action::EngineStarted, Instant::now());
        m
    }
    fn office() -> Option<PeerSummary> {
        Some(PeerSummary {
            id: "aaaaaaaaaaaaaaaa".into(), name: "회사 PC".into(), os: Os::Windows, edge: Edge::Right
        })
    }

    #[test]
    fn tray_without_peer() {
        let v = tray_view(&running(None), Ko, Instant::now());
        assert_eq!(
            v.items,
            vec![TrayItem::Header("연결된 기기 없음".into()), TrayItem::Settings, TrayItem::Separator, TrayItem::Quit]
        );
        assert_eq!(v.icon, TrayIconKind::Connecting);
    }

    #[test]
    fn tray_connected() {
        let mut m = running(office());
        m.apply(Event::Status { state: State::Connected }, Instant::now());
        let v = tray_view(&m, Ko, Instant::now());
        assert_eq!(v.items[0], TrayItem::Header("회사 PC · 연결됨 · 암호화".into()));
        assert!(v.items.contains(&TrayItem::Sharing(true)));
        assert!(v.items.contains(&TrayItem::Clipboard(true)));
        assert_eq!(v.icon, TrayIconKind::Connected);
    }

    #[test]
    fn tray_repair() {
        let mut m = running(office());
        m.apply(Event::TrustBroken { peer_id: "aaaaaaaaaaaaaaaa".into() }, Instant::now());
        let v = tray_view(&m, Ko, Instant::now());
        assert!(v.items.contains(&TrayItem::Repair));
        assert_eq!(v.icon, TrayIconKind::Attention);
    }

    #[test]
    fn tray_paused() {
        let mut m = running(office());
        m.act(Action::SetSharing(false), Instant::now());
        m.apply(Event::Status { state: State::Paused }, Instant::now());
        let v = tray_view(&m, Ko, Instant::now());
        assert_eq!(v.icon, TrayIconKind::Paused);
        assert!(v.items.contains(&TrayItem::Sharing(false)));
    }

    #[test]
    fn tray_engine_down() {
        let mut m = running(office());
        m.act(Action::EngineExited { permissions_ok: true }, Instant::now());
        assert_eq!(tray_view(&m, Ko, Instant::now()).icon, TrayIconKind::Attention);
    }

    #[test]
    fn tray_offers_the_install_only_once_the_package_is_ready() {
        use crate::gui::update::{PkgState, Release};
        let mut m = running(None);
        m.update = Some(Release { version: "v0.6.0".into(), url: "https://github.com/x".into(), package: None });
        for state in [PkgState::None, PkgState::Downloading, PkgState::Installing] {
            m.update_pkg = state;
            let items = tray_view(&m, Ko, Instant::now()).items;
            assert!(items.contains(&TrayItem::Update("v0.6.0".into())), "{state:?}");
            assert!(!items.iter().any(|i| matches!(i, TrayItem::Install(_))), "{state:?}");
        }
        m.update_pkg = PkgState::Ready;
        let items = tray_view(&m, Ko, Instant::now()).items;
        assert!(items.contains(&TrayItem::Install("v0.6.0".into())));
        assert!(!items.iter().any(|i| matches!(i, TrayItem::Update(_))), "one entry, not two");
    }

    #[test]
    fn tray_update_available() {
        let mut m = running(None);
        assert!(!tray_view(&m, Ko, Instant::now()).items.iter().any(|i| matches!(i, TrayItem::Update(_))));
        m.update = Some(crate::gui::update::Release {
            version: "v0.3.0".into(),
            url: "https://github.com/snakeblanket/local-km-share/releases/tag/v0.3.0".into(),
            package: None,
        });
        let v = tray_view(&m, Ko, Instant::now());
        assert_eq!(
            v.items,
            vec![
                TrayItem::Header("연결된 기기 없음".into()),
                TrayItem::Update("v0.3.0".into()),
                TrayItem::Settings,
                TrayItem::Separator,
                TrayItem::Quit
            ]
        );
        assert_eq!(
            fill(crate::gui::i18n::T::MenuUpdate.s(crate::gui::i18n::Lang::En), "v0.3.0"),
            "Update available: v0.3.0…"
        );
    }

    /// I-4: a connection that takes long puts the hint in the tooltip.
    #[test]
    fn tray_tooltip_slow_connecting() {
        let t0 = Instant::now();
        let mut m = running(office());
        m.apply(Event::Status { state: State::Connecting }, t0);
        let hint = crate::gui::i18n::T::SlowConnecting.s(Ko);
        assert!(!tray_view(&m, Ko, t0).tooltip.contains(hint));
        let later = t0 + std::time::Duration::from_secs(31);
        let v = tray_view(&m, Ko, later);
        assert!(v.tooltip.contains(hint), "{}", v.tooltip);
        assert!(v.tooltip.starts_with("Local KVM · 회사 PC"), "{}", v.tooltip);
    }

    #[test]
    fn tray_offers_send_file_only_when_it_can_send() {
        let mut m = running(office());
        let enabled = |m: &Model| {
            tray_view(m, Ko, Instant::now()).items.iter().find_map(|i| match i {
                TrayItem::SendFile(on) => Some(*on),
                _ => None,
            })
        };
        assert_eq!(enabled(&m), Some(false), "shown with a paired device, but off while not connected");
        m.apply(Event::Status { state: State::Connected }, Instant::now());
        assert_eq!(enabled(&m), Some(true));
        m.apply(Event::Status { state: State::Paused }, Instant::now());
        assert_eq!(enabled(&m), Some(false));
        assert_eq!(enabled(&running(None)), None, "no paired device, no item");
    }

    #[test]
    fn tray_shows_transfer_lines_and_show_received() {
        use crate::ipc::{BatchResult, FileDir, FileState};
        let mut m = running(office());
        let t = Instant::now();
        m.apply(Event::Status { state: State::Connected }, t);
        let v = tray_view(&m, Ko, t);
        assert!(!v.items.iter().any(|i| matches!(i, TrayItem::Transfer(_) | TrayItem::ShowReceived)));
        m.apply(
            Event::File {
                dir: FileDir::Recv,
                name: "a.pdf".into(),
                state: FileState::Progress { done: 1, total: 2 },
                index: 1,
                count: 1,
            },
            t,
        );
        let v = tray_view(&m, Ko, t);
        assert_eq!(v.items[1], TrayItem::Transfer("받는 중: a.pdf · 50%".into()), "right under the header");
        assert!(v.items.contains(&TrayItem::CancelTransfer), "a transfer in progress can be cancelled");
        m.apply(
            Event::Batch {
                dir: FileDir::Recv,
                name: "a.pdf".into(),
                folder: false,
                count: 1,
                ok: 1,
                failed: 0,
                result: BatchResult::Done { path: Some("/d/a.pdf".into()) },
                clip: false,
                drag: false,
            },
            t,
        );
        let v = tray_view(&m, Ko, t);
        assert!(v.items.contains(&TrayItem::ShowReceived));
        assert!(!v.items.contains(&TrayItem::CancelTransfer), "nothing left to cancel");
        // Ten seconds later the line is gone, the way to the file stays.
        let later = t + std::time::Duration::from_secs(11);
        let v = tray_view(&m, Ko, later);
        assert!(!v.items.iter().any(|i| matches!(i, TrayItem::Transfer(_))));
        assert!(v.items.contains(&TrayItem::ShowReceived));
    }

    #[test]
    fn tray_offers_files_and_folder_together_and_cancel_only_while_moving() {
        let mut m = running(office());
        let items = |m: &Model| tray_view(m, Ko, Instant::now()).items;
        let v = items(&m);
        assert!(
            v.contains(&TrayItem::SendFile(false)) && v.contains(&TrayItem::SendFolder(false)),
            "off until connected"
        );
        m.apply(Event::Status { state: State::Connected }, Instant::now());
        let v = items(&m);
        assert!(v.contains(&TrayItem::SendFile(true)) && v.contains(&TrayItem::SendFolder(true)));
        assert!(!v.contains(&TrayItem::CancelTransfer));
        m.apply(Event::Status { state: State::Paused }, Instant::now());
        let v = items(&m);
        assert!(v.contains(&TrayItem::SendFile(false)) && v.contains(&TrayItem::SendFolder(false)));
    }

    #[test]
    fn tray_offers_ctrl_alt_del_only_for_a_reachable_windows_peer() {
        let shown = |m: &Model| tray_view(m, Ko, Instant::now()).items.contains(&TrayItem::SecureAttention);
        let at = |m: &mut Model, state| m.apply(Event::Status { state }, Instant::now());
        let mut m = running(office());
        assert!(!shown(&m), "not connected");
        for state in [State::Connected, State::Forwarding, State::Controlled] {
            at(&mut m, state);
            assert!(shown(&m), "{state:?}");
        }
        at(&mut m, State::Paused);
        assert!(!shown(&m), "paused");
        at(&mut m, State::Connected);
        m.sharing = false;
        assert!(!shown(&m), "sharing off, before the engine reports it");
        let mut mac = office();
        mac.as_mut().unwrap().os = Os::MacOS;
        let mut m = running(mac);
        at(&mut m, State::Connected);
        assert!(!shown(&m), "a Mac has no such screen");
    }
}

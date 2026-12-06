//! Settings window + tray icon. The engine runs as a child process (this same binary,
//! launched with `--config <file> --supervised`), so Start/Stop is a clean process lifecycle.

#[allow(dead_code)] // used by the new shell (Task 5)
mod engine;
#[allow(dead_code)]
mod i18n;
#[allow(dead_code)]
mod model;
#[allow(dead_code)]
mod sys;

use crate::config::{self, Settings};
use crate::ipc;
use crate::keymap::{LangKey, MacMod, ModMap};
use anyhow::{anyhow, Context as _, Result};
use eframe::egui;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

const MAX_LOG_LINES: usize = 500;

pub fn run() -> Result<()> {
    #[cfg(windows)]
    unsafe {
        // Launched by double-click: drop the console window that comes with a console-subsystem exe.
        let _ = ::windows::Win32::System::Console::FreeConsole();
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([460.0, 640.0]).with_min_inner_size([420.0, 480.0]),
        ..Default::default()
    };
    eframe::run_native("local-kvm", options, Box::new(|cc| Ok(Box::new({
        install_korean_font(&cc.egui_ctx);
        App::new(&cc.egui_ctx)
    }))))
        .map_err(|e| anyhow!("GUI failed: {e}"))
}

/// egui's built-in fonts have no Hangul. Adds the system Korean font as a fallback so
/// Korean labels and log lines render instead of showing boxes.
fn install_korean_font(ctx: &egui::Context) {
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
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        fonts.families.entry(family).or_default().push("korean".into());
    }
    ctx.set_fonts(fonts);
}

// ---------------------------------------------------------------- settings
// Placeholder form until the GUI rewrite: pairing and the peer record live in the engine.

fn config_path() -> PathBuf {
    config::config_dir().join("config.toml")
}

// ---------------------------------------------------------------- engine process

#[derive(Default)]
struct Shared {
    log: Mutex<VecDeque<String>>,
    state: Mutex<String>, // "", waiting, connected, remote, controlled
}

impl Shared {
    fn push_log(&self, line: String) {
        let mut l = self.log.lock().unwrap();
        if l.len() >= MAX_LOG_LINES {
            l.pop_front();
        }
        l.push_back(line);
    }
}

struct Engine {
    child: Child,
    stdin: Option<ChildStdin>,
}

fn pump(reader: impl std::io::Read + Send + 'static, shared: Arc<Shared>, ctx: egui::Context) {
    thread::spawn(move || {
        for line in BufReader::new(reader).lines().map_while(|l| l.ok()) {
            match serde_json::from_str::<ipc::Event>(&line) {
                Ok(ipc::Event::Status { state }) => {
                    *shared.state.lock().unwrap() = match state {
                        ipc::State::Connected => "connected",
                        ipc::State::Forwarding => "remote",
                        ipc::State::Controlled => "controlled",
                        _ => "waiting",
                    }
                    .to_string()
                }
                Ok(ipc::Event::Log { line }) => shared.push_log(line),
                Ok(_) => {}
                Err(_) => shared.push_log(line),
            }
            ctx.request_repaint();
        }
    });
}

fn spawn_engine(cfg: &PathBuf, shared: &Arc<Shared>, ctx: &egui::Context) -> Result<Engine> {
    let exe = std::env::current_exe().context("locating own executable")?;
    let mut cmd = Command::new(exe);
    cmd.arg("--config").arg(cfg).arg("--supervised");
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd.spawn().context("starting engine")?;
    let stdin = child.stdin.take();
    pump(child.stdout.take().unwrap(), shared.clone(), ctx.clone());
    pump(child.stderr.take().unwrap(), shared.clone(), ctx.clone());
    Ok(Engine { child, stdin })
}

impl Engine {
    /// Closing stdin tells the engine to release keys/buttons and exit; kill if it does not.
    fn stop(mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(30));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---------------------------------------------------------------- tray

struct Tray {
    icon: TrayIcon,
    toggle: MenuItem,
    show_id: MenuId,
    toggle_id: MenuId,
    quit_id: MenuId,
    events: Receiver<MenuId>,
}

fn make_icon() -> Icon {
    const N: u32 = 32;
    let mut rgba = Vec::with_capacity((N * N * 4) as usize);
    for y in 0..N {
        for x in 0..N {
            let (dx, dy) = (x as f32 - 15.5, y as f32 - 15.5);
            let d = (dx * dx + dy * dy).sqrt();
            let px: [u8; 4] = if d <= 6.0 {
                [255, 255, 255, 255]
            } else if d <= 14.5 {
                [48, 120, 240, 255]
            } else {
                [0, 0, 0, 0]
            };
            rgba.extend_from_slice(&px);
        }
    }
    Icon::from_rgba(rgba, N, N).expect("valid icon")
}

fn make_tray(ctx: &egui::Context) -> Option<Tray> {
    let menu = Menu::new();
    let show = MenuItem::new("Show window", true, None);
    let toggle = MenuItem::new("Start", true, None);
    let quit = MenuItem::new("Quit", true, None);
    menu.append_items(&[&show, &toggle, &PredefinedMenuItem::separator(), &quit]).ok()?;
    let icon = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("local-kvm: stopped")
        .with_icon(make_icon())
        .build()
        .ok()?;

    let (tx, rx) = mpsc::channel();
    let ctx = ctx.clone();
    MenuEvent::set_event_handler(Some(Arc::new(move |ev: MenuEvent| {
        let _ = tx.send(ev.id);
        ctx.request_repaint();
    })));
    Some(Tray {
        icon,
        show_id: show.id().clone(),
        toggle_id: toggle.id().clone(),
        quit_id: quit.id().clone(),
        toggle,
        events: rx,
    })
}

// ---------------------------------------------------------------- app

struct App {
    settings: Settings,
    path: PathBuf,
    shared: Arc<Shared>,
    engine: Option<Engine>,
    error: Option<String>,
    /// Set when config.toml exists but could not be read; saving would overwrite it, so Start is refused.
    load_error: Option<String>,
    tray: Option<Tray>,
    last_title: String,
    quitting: bool,
}

impl App {
    fn new(ctx: &egui::Context) -> Self {
        let path = config_path();
        let (settings, load_error) = match Settings::load(&path) {
            Ok(s) => (s, None),
            Err(e) => {
                log::error!("{e:#}");
                (Settings::default(), Some(format!("{e:#}")))
            }
        };
        App {
            settings,
            error: load_error.clone(),
            load_error,
            tray: make_tray(ctx),
            path,
            shared: Arc::new(Shared::default()),
            engine: None,
            last_title: String::new(),
            quitting: false,
        }
    }

    fn running(&self) -> bool {
        self.engine.is_some()
    }

    fn start(&mut self, ctx: &egui::Context) {
        if let Some(e) = &self.load_error {
            self.error = Some(format!("config.toml was not loaded, so it will not be overwritten: {e}"));
            return;
        }
        self.error = None;
        // The engine owns the paired-device record (pairing, layout, unpair write it):
        // never overwrite it with the copy this window loaded at startup.
        match Settings::load(&self.path) {
            Ok(disk) => self.settings.peer = disk.peer,
            Err(e) => {
                // Writing back would replace the engine's record with this window's stale copy.
                let msg = format!("config.toml could not be re-read, not starting (nothing was written): {e:#}");
                self.shared.push_log(msg.clone());
                self.error = Some(msg);
                return;
            }
        }
        let write = || self.settings.save(&self.path);
        if let Err(e) = write() {
            self.error = Some(format!("Cannot save config: {e}"));
            return;
        }
        self.shared.log.lock().unwrap().clear();
        *self.shared.state.lock().unwrap() = "waiting".into();
        match spawn_engine(&self.path, &self.shared, ctx) {
            Ok(e) => self.engine = Some(e),
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }

    fn stop(&mut self) {
        if let Some(e) = self.engine.take() {
            e.stop();
        }
        self.shared.state.lock().unwrap().clear();
    }

    fn toggle(&mut self, ctx: &egui::Context) {
        if self.running() {
            self.stop();
        } else {
            self.start(ctx);
        }
    }

    /// Detects an engine that exited on its own (bad config, missing permission, port in use...).
    fn poll_engine(&mut self) {
        let exited = match &mut self.engine {
            Some(e) => e.child.try_wait().ok().flatten(),
            None => None,
        };
        if let Some(status) = exited {
            self.engine = None;
            self.shared.state.lock().unwrap().clear();
            self.error = Some(format!("Engine stopped ({status}). See the log below."));
        }
    }

    fn status_text(&self) -> (&'static str, egui::Color32) {
        if !self.running() {
            return ("Stopped", egui::Color32::GRAY);
        }
        match self.shared.state.lock().unwrap().as_str() {
            "connected" => ("Connected", egui::Color32::from_rgb(60, 180, 90)),
            "remote" => ("Controlling the other machine", egui::Color32::from_rgb(70, 140, 250)),
            "controlled" => ("Controlled by the other machine", egui::Color32::from_rgb(170, 110, 240)),
            _ => ("Waiting for the other machine...", egui::Color32::from_rgb(230, 170, 40)),
        }
    }

    fn handle_tray(&mut self, ctx: &egui::Context) {
        let ids: Vec<MenuId> = match &self.tray {
            Some(t) => t.events.try_iter().collect(),
            None => return,
        };
        for id in ids {
            let (show, toggle, quit) = {
                let t = self.tray.as_ref().unwrap();
                (id == t.show_id, id == t.toggle_id, id == t.quit_id)
            };
            if show {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            } else if toggle {
                self.toggle(ctx);
            } else if quit {
                self.quitting = true;
                self.stop();
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    fn refresh_tray(&mut self) {
        let (text, _) = self.status_text();
        let title = format!("local-kvm: {text}");
        if title == self.last_title {
            return;
        }
        if let Some(t) = &self.tray {
            let _ = t.icon.set_tooltip(Some(&title));
            t.toggle.set_text(if self.running() { "Stop" } else { "Start" });
        }
        self.last_title = title;
    }
}

impl eframe::App for App {
    /// Runs even while the window is hidden, so tray actions and engine exits are still handled.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_tray(ctx);
        self.poll_engine();
        self.refresh_tray();
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        // Close button hides to the tray (if there is one) instead of quitting.
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            if self.tray.is_some() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            } else {
                self.stop();
            }
        }

        egui::CentralPanel::default().show(ui, |ui| {
            let (text, color) = self.status_text();
            ui.horizontal(|ui| {
                ui.heading("local-kvm");
                ui.colored_label(color, text);
            });
            ui.add_space(6.0);

            let running = self.running();
            let label = if running { "Stop" } else { "Start" };
            if ui.add_sized([ui.available_width(), 34.0], egui::Button::new(label)).clicked() {
                self.toggle(&ctx);
            }
            if let Some(err) = &self.error {
                ui.colored_label(egui::Color32::from_rgb(230, 80, 80), err);
            }
            ui.add_space(8.0);
            ui.separator();

            ui.add_enabled_ui(!running, |ui| self.settings_form(ui));

            ui.separator();
            ui.label("Log");
            egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
                for line in self.shared.log.lock().unwrap().iter() {
                    ui.monospace(line);
                }
            });
        });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.quitting = true;
        self.stop();
    }
}

impl App {
    fn settings_form(&mut self, ui: &mut egui::Ui) {
        let s = &mut self.settings;
        egui::Grid::new("settings").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
            ui.label("Edge inset (px)");
            ui.add(egui::DragValue::new(&mut s.edge_inset).range(2..=200));
            ui.end_row();

            ui.label("Invert scroll");
            ui.horizontal(|ui| {
                ui.checkbox(&mut s.invert_scroll_x, "horizontal");
                ui.checkbox(&mut s.invert_scroll_y, "vertical");
            });
            ui.end_row();

            ui.label("Clipboard");
            ui.checkbox(&mut s.clipboard, "Share text when the cursor moves across");
            ui.end_row();
        });

        ui.add_space(4.0);
        ui.collapsing("Modifier keys (Windows <-> Mac)", |ui| {
            ui.label("Used only when the two machines run different OSes.");
            egui::Grid::new("keymap").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                let k = &mut s.keymap;
                for (label, slot) in [
                    ("Left Ctrl = Mac", &mut k.lctrl),
                    ("Right Ctrl = Mac", &mut k.rctrl),
                    ("Left Alt = Mac", &mut k.lalt),
                    ("Right Alt = Mac", &mut k.ralt),
                    ("Left Win = Mac", &mut k.lwin),
                    ("Right Win = Mac", &mut k.rwin),
                ] {
                    ui.label(label);
                    egui::ComboBox::from_id_salt(label).selected_text(slot.name()).show_ui(ui, |ui| {
                        for m in MacMod::ALL {
                            ui.selectable_value(slot, m, m.name());
                        }
                    });
                    ui.end_row();
                }
                ui.label("Korean 한/영 key = Mac");
                egui::ComboBox::from_id_salt("hangul").selected_text(k.hangul.name()).show_ui(ui, |ui| {
                    for l in LangKey::ALL {
                        ui.selectable_value(&mut k.hangul, l, l.name());
                    }
                });
                ui.end_row();
            });
            if ui.button("Reset to defaults").clicked() {
                s.keymap = ModMap::default();
            }
        });
    }
}

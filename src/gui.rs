//! Settings window + tray icon. The engine runs as a child process (this same binary,
//! launched with `--config <file> --supervised`), so Start/Stop is a clean process lifecycle.

use crate::config::{self, Role, DEFAULT_CLIENT_BIND, DEFAULT_MASTER_BIND};
use crate::input::Edge;
use crate::keymap::{LangKey, MacMod, ModMap};
use anyhow::{anyhow, Context as _, Result};
use eframe::egui;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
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

struct Settings {
    role: Role,
    bind: String,
    peer: String,
    edge: Edge,
    edge_inset: i32,
    invert_x: bool,
    invert_y: bool,
    clipboard: bool,
    keymap: ModMap,
}

impl Settings {
    fn default_bind(role: Role) -> &'static str {
        match role {
            Role::Master => DEFAULT_MASTER_BIND,
            Role::Client => DEFAULT_CLIENT_BIND,
        }
    }

    fn defaults() -> Self {
        let role = Role::Master;
        Settings {
            role,
            bind: Self::default_bind(role).into(),
            peer: String::new(),
            edge: Edge::Right,
            edge_inset: 16,
            invert_x: false,
            invert_y: false,
            clipboard: true,
            keymap: ModMap::default(),
        }
    }

    fn load(path: &PathBuf) -> Self {
        let mut s = Self::defaults();
        if let Ok(f) = config::read_file(path) {
            s.role = f.role.unwrap_or(s.role);
            s.bind = f.bind.map(|b| b.to_string()).unwrap_or_else(|| Self::default_bind(s.role).into());
            s.peer = f.peer.map(|p| p.to_string()).unwrap_or_default();
            s.edge = f.edge.unwrap_or(s.edge);
            s.edge_inset = f.edge_inset.unwrap_or(s.edge_inset);
            s.invert_x = f.invert_scroll_x;
            s.invert_y = f.invert_scroll_y;
            s.clipboard = f.clipboard.unwrap_or(true);
            s.keymap = f.keymap;
        }
        s
    }

    fn validate(&self) -> Result<()> {
        self.bind.trim().parse::<SocketAddr>().map_err(|_| anyhow!("Bind must look like 0.0.0.0:24800"))?;
        match (self.peer.trim().is_empty(), self.role) {
            (true, Role::Client) => Err(anyhow!("Enter the other machine's address, e.g. 192.168.0.10:24800")),
            (false, _) => self
                .peer
                .trim()
                .parse::<SocketAddr>()
                .map(|_| ())
                .map_err(|_| anyhow!("Peer must look like 192.168.0.10:24800")),
            _ => Ok(()),
        }
    }

    fn to_toml(&self) -> String {
        let k = &self.keymap;
        let mut s = format!(
            "role = \"{}\"\nbind = \"{}\"\nedge = \"{}\"\nedge_inset = {}\ninvert_scroll_x = {}\ninvert_scroll_y = {}\nclipboard = {}\n",
            if self.role == Role::Master { "master" } else { "client" },
            self.bind.trim(),
            edge_name(self.edge),
            self.edge_inset,
            self.invert_x,
            self.invert_y,
            self.clipboard,
        );
        if !self.peer.trim().is_empty() {
            s.push_str(&format!("peer = \"{}\"\n", self.peer.trim()));
        }
        s.push_str(&format!(
            "\n[keymap]\nlctrl = \"{}\"\nrctrl = \"{}\"\nlalt = \"{}\"\nralt = \"{}\"\nlwin = \"{}\"\nrwin = \"{}\"\nhangul = \"{}\"\n",
            k.lctrl.name(),
            k.rctrl.name(),
            k.lalt.name(),
            k.ralt.name(),
            k.lwin.name(),
            k.rwin.name(),
            k.hangul.name(),
        ));
        s
    }
}

fn edge_name(e: Edge) -> &'static str {
    match e {
        Edge::Left => "left",
        Edge::Right => "right",
        Edge::Top => "top",
        Edge::Bottom => "bottom",
    }
}

fn config_path() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support"))
    } else {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config"))
    };
    base.unwrap_or_else(|| PathBuf::from(".")).join("local-kvm").join("config.toml")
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
            match line.strip_prefix("@status:") {
                Some(state) => *shared.state.lock().unwrap() = state.trim().to_string(),
                None => shared.push_log(line),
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
    tray: Option<Tray>,
    last_title: String,
    quitting: bool,
}

impl App {
    fn new(ctx: &egui::Context) -> Self {
        let path = config_path();
        App {
            settings: Settings::load(&path),
            tray: make_tray(ctx),
            path,
            shared: Arc::new(Shared::default()),
            engine: None,
            error: None,
            last_title: String::new(),
            quitting: false,
        }
    }

    fn running(&self) -> bool {
        self.engine.is_some()
    }

    fn start(&mut self, ctx: &egui::Context) {
        self.error = None;
        if let Err(e) = self.settings.validate() {
            self.error = Some(e.to_string());
            return;
        }
        let write = || -> Result<()> {
            if let Some(dir) = self.path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(&self.path, self.settings.to_toml())?;
            Ok(())
        };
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
            // Both machines share their mouse/keyboard; this only decides who dials whom.
            ui.label("Connection");
            // Stacked: side by side the two labels run past the window edge.
            ui.vertical(|ui| {
                let before = s.role;
                ui.radio_value(&mut s.role, Role::Master, "Wait for the other machine");
                ui.radio_value(&mut s.role, Role::Client, "Connect to the other machine");
                if s.role != before && s.bind == Settings::default_bind(before) {
                    s.bind = Settings::default_bind(s.role).into();
                }
            });
            ui.end_row();

            ui.label(if s.role == Role::Master { "Listen address" } else { "Local UDP address" });
            ui.text_edit_singleline(&mut s.bind);
            ui.end_row();

            ui.label(if s.role == Role::Master { "Allowed IP (optional)" } else { "Other machine's address" });
            ui.text_edit_singleline(&mut s.peer);
            ui.end_row();

            ui.label("Other machine is on my");
            ui.horizontal(|ui| {
                egui::ComboBox::from_id_salt("edge").selected_text(edge_name(s.edge)).show_ui(ui, |ui| {
                    for e in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
                        ui.selectable_value(&mut s.edge, e, edge_name(e));
                    }
                });
                ui.weak(format!("(set it to {} there)", edge_name(s.edge.opposite())));
            });
            ui.end_row();

            ui.label("Edge inset (px)");
            ui.add(egui::DragValue::new(&mut s.edge_inset).range(2..=200));
            ui.end_row();

            ui.label("Invert scroll");
            ui.horizontal(|ui| {
                ui.checkbox(&mut s.invert_x, "horizontal");
                ui.checkbox(&mut s.invert_y, "vertical");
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

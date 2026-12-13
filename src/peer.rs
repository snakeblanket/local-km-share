//! Peer engine: both machines share their keyboard and mouse with each other, like
//! Mouse Without Borders. Either machine's mouse can cross to the other screen.
//!
//! Each machine is always in one of three modes:
//!
//! * `LOCAL`       its own input stays here.
//! * `FORWARDING`  its cursor crossed `edge`: its input goes to the other machine and is
//!   swallowed here (cursor locked).
//! * `CONTROLLED`  the other machine's input is injected here.
//!
//! ```text
//! LOCAL      --(own cursor reaches `edge`)-----------> FORWARDING  (EnterScreen sent)
//! FORWARDING --(LeaveScreen received)----------------> LOCAL       (cursor put back on `edge`)
//! FORWARDING --(failsafe Ctrl+Alt+Shift+Q)-----------> LOCAL       (ReleaseAll sent)
//! LOCAL      --(EnterScreen received)----------------> CONTROLLED
//! FORWARDING --(EnterScreen received, tie loser)-----> CONTROLLED  (both crossed at once; the
//!                                                       smaller device_id keeps forwarding)
//! CONTROLLED --(injected cursor pushed out of `edge`)-> LOCAL      (LeaveScreen sent)
//! CONTROLLED --(own physical input)------------------> LOCAL       (LeaveScreen sent: take back)
//! CONTROLLED --(ReleaseAll received)-----------------> LOCAL
//! any        --(connection lost)---------------------> LOCAL
//! ```
//!
//! Connections (discovery, pairing, the encrypted channel) live in `conn`, which hands each
//! authenticated session to this engine through `EngineLink`. Motion goes over UDP sealed
//! with `udpcrypt`; everything else over the Noise channel.
//!
//! Our own injected events never reach `on_event` (Windows flags them as injected, the
//! macOS backend marks them), so only real local input can take control back.

use crate::clipboard::ClipSync;
use crate::clipbundle::Bundle;
use crate::config::Settings;
use crate::conn::{Closer, EngineLink, SessionInfo};
use crate::filexfer::ClipHooks;
use crate::filexfer::FileSync;
use crate::input::{is_failsafe, update_mods, Button, Desktop, Edge, HookHandler, RawEvent, Rect};
use crate::ipc::{Event, State};
use crate::keymap::{remap_mac_to_win, remap_win_to_mac, win_ime_key_to_mac};
use crate::platform::{self, Injector};
use crate::protocol::{seq_newer, MotionPacket, Msg, Os};
use crate::udpcrypt;
use log::{info, warn};
use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, Once};
use std::thread;
use std::time::{Duration, Instant};

const LOCAL: u8 = 0;
const FORWARDING: u8 = 1;
const CONTROLLED: u8 = 2;

/// Physical mouse movement (|dx|+|dy| in one event) that takes control back while this
/// machine is being controlled. Ignores sub-pixel jitter from a bumped desk.
const TAKEBACK_MOVE: i32 = 3;

/// How often a connected machine checks whether its displays changed.
const DISPLAY_POLL: Duration = Duration::from_secs(2);

/// The new desktop if `screens` differs from `cur`'s, else `None`.
fn changed_desktop(cur: &Desktop, screens: Vec<Rect>) -> Option<Desktop> {
    let desk = Desktop::new(screens);
    (desk.screens != cur.screens).then_some(desk)
}

/// An `EnterScreen` arrives while we are forwarding too: both cursors crossed at the same
/// moment. Exactly one side must give way, otherwise both become Controlled and neither
/// cursor is anywhere. The side that wins keeps forwarding and ignores the other's request.
fn ignores_enter(mode: u8, wins_ties: bool) -> bool {
    mode == FORWARDING && wins_ties
}

/// No UDP (not even keepalives) from the other machine for this long while connected:
/// its UDP is being dropped, so ask it to send mouse movement over TCP.
const UDP_SILENCE: Duration = Duration::from_secs(3);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(1);

struct Link {
    tcp: Sender<Msg>,
    /// [dx, dy, scroll_x, scroll_y] handed to the UDP sender (never blocks the hook).
    motion: Sender<[i32; 4]>,
}

/// State touched by the input hook. One lock, held only briefly.
#[derive(Default)]
struct HookState {
    link: Option<Link>,
    mods: u8,
    /// Where the local cursor was at its last move; where the switch hotkey hands control over.
    last_pos: Option<(i32, i32)>,
    /// Keys/buttons whose DOWN went through locally before we started forwarding.
    /// Their UP must also go through locally or they would stay stuck here.
    local_keys: HashSet<u16>,
    local_buttons: HashSet<Button>,
}

/// Keys/buttons we injected on behalf of the other machine and have not released yet.
#[derive(Default)]
struct Held {
    keys: HashSet<u16>,
    buttons: HashSet<Button>,
}

/// Work the hook thread must not do itself (injecting from inside a low-level hook can
/// stall it past the OS timeout).
enum Job {
    ReleaseInjected,
}

/// What the UDP receiver needs to accept a datagram of the current session.
#[derive(Clone, Copy)]
struct UdpRx {
    ip: IpAddr,
    session: u32,
    key: [u8; 32],
}

/// How long the engine lets the switch hotkey through after the settings window starts recording a
/// new one, if the window never says it stopped.
pub const HOTKEY_RECORDING_SECS: u64 = 30;

pub struct Peer {
    /// Shared with `conn` (keymap, scroll inversion, inset; the peer record is conn's).
    settings: Arc<Mutex<Settings>>,
    events: Sender<Event>,
    /// Edge of this screen the other machine is on (`edge_code`); read on every local move.
    edge: AtomicU8,
    /// SetSharing{on:false}: the hook passes everything through and edges do not cross.
    sharing: AtomicBool,
    /// While the settings window records a new switch hotkey, the hotkey is let through until
    /// this many ms after `epoch` (0: not recording).
    hotkey_paused_until: AtomicU64,
    /// This machine's displays; refreshed at every connection.
    desk: Mutex<Desktop>,
    inj: Injector,
    mode: AtomicU8,
    hook: Mutex<HookState>,
    held: Mutex<Held>,
    /// Virtual cursor position while controlled; avoids querying the OS for every packet.
    pos: Mutex<(i32, i32)>,
    /// Bumped per session so per-session threads notice they are stale.
    gen: AtomicU64,
    /// Current session's UDP receive state; `None` while disconnected.
    udp_rx: Mutex<Option<UdpRx>>,
    udp_started: Once,
    udp_port: AtomicU64,
    /// The other machine's OS (`os_code`); modifier keys are remapped only if it differs
    /// from ours. Read on every injected key, so an atomic rather than a lock.
    peer_os: AtomicU8,
    /// This side keeps control when both cursors cross at the same moment (see `SessionInfo`).
    wins_ties: AtomicBool,
    /// Last accepted UDP `seq`, tagged with `SEQ_VALID`; 0 = none yet this session.
    last_seq: AtomicU64,
    /// When the last UDP datagram from the other machine arrived, in ms since `epoch`.
    udp_seen: AtomicU64,
    epoch: Instant,
    /// The other machine cannot receive our UDP: send motion over TCP.
    motion_over_tcp: Arc<AtomicBool>,
    clip: ClipSync,
    files: FileSync,
    jobs: Sender<Job>,
}

impl Peer {
    /// Creates the engine and its job thread. The caller runs `platform::run_hook` with it
    /// and hands it to `conn::run` as the `EngineLink`.
    pub fn new(settings: Arc<Mutex<Settings>>, events: Sender<Event>) -> std::io::Result<Arc<Peer>> {
        let desk = Desktop::new(platform::screens());
        let (edge, clipboard) = {
            let s = settings.lock().unwrap();
            (s.peer.as_ref().map(|p| p.edge).unwrap_or(Edge::Right), s.clipboard)
        };
        info!("displays {:?}", desk.screens);
        let (jobs, job_rx) = mpsc::channel();
        let files = FileSync::new(events.clone());
        let clip = ClipSync::with_files(clipboard, files.clone());
        {
            // The file worker and the clipboard worker reach each other through these.
            let (got, retry) = (clip.clone(), clip.clone());
            files.set_clip_hooks(ClipHooks {
                received: Arc::new(move |paths| got.apply_files(paths)),
                send_failed: Arc::new(move || retry.forget_files()),
            });
        }
        let peer = Arc::new(Peer {
            inj: Injector::new(),
            clip,
            files,
            settings,
            events,
            edge: AtomicU8::new(edge_code(edge)),
            sharing: AtomicBool::new(true),
            hotkey_paused_until: AtomicU64::new(0),
            desk: Mutex::new(desk),
            mode: AtomicU8::new(LOCAL),
            hook: Mutex::new(HookState::default()),
            held: Mutex::new(Held::default()),
            pos: Mutex::new((0, 0)),
            gen: AtomicU64::new(0),
            udp_rx: Mutex::new(None),
            udp_started: Once::new(),
            udp_port: AtomicU64::new(0),
            peer_os: AtomicU8::new(os_code(Os::current())),
            wins_ties: AtomicBool::new(false),
            last_seq: AtomicU64::new(0),
            udp_seen: AtomicU64::new(0),
            epoch: Instant::now(),
            motion_over_tcp: Arc::new(AtomicBool::new(false)),
            jobs,
        });
        let p = peer.clone();
        thread::Builder::new().name("peer-jobs".into()).spawn(move || {
            for job in job_rx {
                match job {
                    Job::ReleaseInjected => p.release_injected(),
                }
            }
        })?;
        Ok(peer)
    }

    fn edge(&self) -> Edge {
        edge_from_code(self.edge.load(Ordering::Relaxed))
    }

    fn inset(&self) -> i32 {
        self.settings.lock().unwrap().edge_inset
    }

    fn status(&self, state: State) {
        let _ = self.events.send(Event::Status { state });
    }

    /// The state to show when neither side is controlling.
    fn idle_state(&self) -> State {
        if self.sharing.load(Ordering::SeqCst) {
            State::Connected
        } else {
            State::Paused
        }
    }
}

/// `conn`'s view of the engine. A wrapper so the per-session threads can hold the `Arc<Peer>`.
pub struct PeerLink(pub Arc<Peer>);

impl EngineLink for PeerLink {
    fn on_connected(&self, s: SessionInfo) {
        self.0.connected(s)
    }

    fn on_msg(&self, m: Msg) {
        self.0.on_msg(m)
    }

    fn on_disconnected(&self) {
        self.0.disconnect();
    }

    fn set_edge(&self, edge: Edge) {
        self.0.edge.store(edge_code(edge), Ordering::SeqCst);
    }

    fn set_sharing(&self, on: bool) {
        self.0.set_sharing(on)
    }

    fn set_clipboard(&self, on: bool) {
        self.0.clip.set_enabled(on)
    }

    fn send_files(&self, paths: Vec<String>, folder: bool) {
        self.0.send_files(paths, folder)
    }

    fn cancel_files(&self) {
        self.0.files.cancel()
    }

    fn set_hotkey_recording(&self, on: bool) {
        let until = if on { self.0.epoch.elapsed().as_millis() as u64 + HOTKEY_RECORDING_SECS * 1000 } else { 0 };
        self.0.hotkey_paused_until.store(until, Ordering::SeqCst);
    }
}

impl Peer {
    fn connected(self: &Arc<Self>, s: SessionInfo) {
        let gen = self.gen.fetch_add(1, Ordering::SeqCst) + 1;
        self.peer_os.store(os_code(s.peer_os), Ordering::SeqCst);
        self.edge.store(edge_code(s.edge), Ordering::SeqCst);
        self.wins_ties.store(s.wins_ties, Ordering::SeqCst);
        self.last_seq.store(0, Ordering::SeqCst);
        self.mark_udp_seen();
        self.motion_over_tcp.store(false, Ordering::SeqCst);
        *self.udp_rx.lock().unwrap() = Some(UdpRx { ip: s.udp_dest.ip(), session: s.session, key: s.keys.recv });
        self.clip.reset();
        self.files.abort("not_connected");
        self.files.set_side(s.wins_ties);
        // Displays may have been plugged in or rearranged since the last connection.
        self.refresh_displays();
        if let Ok(a) = s.udp.local_addr() {
            self.udp_port.store(a.port() as u64, Ordering::Relaxed);
        }
        let (udp, me) = (s.udp.clone(), self.clone());
        self.udp_started.call_once(move || {
            let _ = thread::Builder::new().name("peer-udp".into()).spawn(move || me.udp_loop(&udp));
        });

        let (mtx, mrx) = mpsc::channel();
        let sender = MotionSender {
            udp: s.udp.clone(),
            dest: s.udp_dest,
            tx: UdpTx::new(s.keys.send, s.session),
            tcp: s.tcp.clone(),
            over_tcp: self.motion_over_tcp.clone(),
            close: s.close.clone(),
        };
        let _ = thread::Builder::new().name("peer-motion".into()).spawn(move || sender.run(mrx));
        let (me, tcp) = (self.clone(), s.tcp.clone());
        let _ = thread::Builder::new().name("peer-udp-watch".into()).spawn(move || me.watch_udp(gen, tcp));
        let me = self.clone();
        let _ = thread::Builder::new().name("peer-displays".into()).spawn(move || me.watch_displays(gen));
        self.hook.lock().unwrap().link = Some(Link { tcp: s.tcp, motion: mtx });
        info!("connected ({:?}); move the cursor to the {:?} edge to cross over", s.peer_os, s.edge);
    }

    fn on_msg(&self, m: Msg) {
        match m {
            Msg::EnterScreen { ratio } => self.enter(ratio),
            Msg::LeaveScreen { ratio } => self.return_local(ratio),
            Msg::ReleaseAll => self.released(),
            Msg::Key { vk, down } => self.inject_key(vk, down),
            Msg::MouseButton { button, down } => self.inject_button(button, down),
            Msg::Clipboard { text } => self.clip.apply(text),
            Msg::ClipboardRich { items } => {
                if let Some(b) = Bundle::from_items(&items) {
                    self.clip.apply_rich(b);
                }
            }
            Msg::BlobStart { .. }
            | Msg::BlobChunk { .. }
            | Msg::BlobAck { .. }
            | Msg::BlobEnd { .. }
            | Msg::BlobCancel { .. }
            | Msg::FilesOffer { .. }
            | Msg::FilesReply { .. }
            | Msg::FilesDone { .. }
            | Msg::FilesCancel { .. } => self.on_blob(m),
            Msg::Motion { dx, dy, scroll_x, scroll_y } => {
                if self.controlled() {
                    self.apply_motion(dx, dy, scroll_x, scroll_y);
                }
            }
            Msg::UdpStatus { ok } => {
                self.motion_over_tcp.store(!ok, Ordering::SeqCst);
                if ok {
                    info!("the other machine receives our UDP again: mouse movement back on UDP");
                } else {
                    warn!("the other machine gets no UDP from us (firewall?): sending mouse movement over TCP");
                }
            }
            // Handshake, pairing and layout messages are conn's business.
            _ => {}
        }
    }

    /// A `Blob*` message: to the clipboard's image worker or to the file worker.
    fn on_blob(&self, m: Msg) {
        let sharing = self.sharing.load(Ordering::SeqCst);
        // Paused: refuse, so the other side does not wait for an answer.
        match m {
            Msg::BlobStart { id, .. } if !sharing => {
                send_tcp(&self.hook.lock().unwrap(), Msg::BlobCancel { id });
                return;
            }
            Msg::FilesOffer { batch, clip, .. } => {
                if let Some(why) = offer_refusal(sharing, self.clip.is_enabled(), clip) {
                    let reply = Msg::FilesReply { batch, accept: false, reason: Some(why.into()) };
                    send_tcp(&self.hook.lock().unwrap(), reply);
                    return;
                }
            }
            _ => {}
        }
        let link = self.hook.lock().unwrap().link.as_ref().map(|l| l.tcp.clone());
        let Some(link) = link else { return };
        match route(&m) {
            Route::File => self.files.blob_msg(m, link),
            Route::Image => self.clip.blob_msg(m, link),
        }
    }

    fn send_files(&self, paths: Vec<String>, folder: bool) {
        let link = self.hook.lock().unwrap().link.as_ref().map(|l| l.tcp.clone());
        let paths = paths.into_iter().map(std::path::PathBuf::from).collect();
        self.files.send_files(paths, folder, link, !self.sharing.load(Ordering::SeqCst));
    }

    fn set_sharing(&self, on: bool) {
        self.sharing.store(on, Ordering::SeqCst);
        if on {
            return;
        }
        // Paused: nothing may keep moving in either direction.
        self.clip.abort_transfers();
        self.files.abort("paused");
        let h = self.hook.lock().unwrap();
        match self.mode.load(Ordering::SeqCst) {
            FORWARDING => self.force_local(&h),
            CONTROLLED => self.take_back(&h),
            _ => {}
        }
    }
}

// ---------------------------------------------------------------- connection

impl Peer {
    /// Watches UDP from the other machine for one session. The other side sends a
    /// keepalive every second, so silence means a firewall drops its UDP: tell it to send
    /// mouse movement over TCP until UDP comes through again.
    /// Re-reads this machine's displays and adopts them if they changed.
    fn refresh_displays(&self) {
        let mut cur = self.desk.lock().unwrap();
        if let Some(desk) = changed_desktop(&cur, platform::screens()) {
            info!("displays changed: {:?}", desk.screens);
            *cur = desk;
        }
    }

    /// While connected, notices a monitor being plugged in, removed or rearranged, so the
    /// edge keeps matching the real desktop without reconnecting.
    fn watch_displays(&self, gen: u64) {
        loop {
            thread::sleep(DISPLAY_POLL);
            if self.gen.load(Ordering::SeqCst) != gen || self.hook.lock().unwrap().link.is_none() {
                return;
            }
            self.refresh_displays();
        }
    }

    fn watch_udp(&self, gen: u64, tcp: Sender<Msg>) {
        let mut blocked = false;
        loop {
            thread::sleep(Duration::from_millis(500));
            if self.gen.load(Ordering::SeqCst) != gen || self.hook.lock().unwrap().link.is_none() {
                return; // session over; dropping `tcp` lets its writer finish
            }
            let silent =
                self.now_ms().saturating_sub(self.udp_seen.load(Ordering::Relaxed)) > UDP_SILENCE.as_millis() as u64;
            if silent == blocked {
                continue;
            }
            blocked = silent;
            if tcp.send(Msg::UdpStatus { ok: !blocked }).is_err() {
                return;
            }
            if blocked {
                let port = self.udp_port.load(Ordering::Relaxed);
                warn!(
                    "no UDP from the other machine for {}s: this machine's firewall is probably blocking UDP port {port}. \
                     Mouse movement falls back to TCP; allow UDP {port} for the lowest latency.",
                    UDP_SILENCE.as_secs()
                );
            } else {
                info!("UDP from the other machine is arriving again");
            }
        }
    }

    /// Connection gone: back to local control so neither cursor can stay trapped.
    pub fn disconnect(&self) {
        *self.udp_rx.lock().unwrap() = None;
        self.clip.abort_transfers();
        self.files.abort("not_connected");
        let prev = {
            let mut h = self.hook.lock().unwrap();
            h.link = None;
            self.mode.swap(LOCAL, Ordering::SeqCst)
        };
        match prev {
            FORWARDING => {
                platform::unlock_cursor();
                warn!("connection lost while controlling the other machine: local control restored");
            }
            CONTROLLED => self.release_injected(),
            _ => {}
        }
    }
}

// ---------------------------------------------------------------- forwarding side

impl Peer {
    /// The other machine says control comes back here (cursor left its screen, or its
    /// own input took over).
    fn return_local(&self, ratio: f32) {
        let _h = self.hook.lock().unwrap();
        if self.mode.compare_exchange(FORWARDING, LOCAL, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return;
        }
        let (x, y) = self.desk.lock().unwrap().place(self.edge(), ratio, self.inset());
        platform::unlock_cursor();
        platform::set_cursor_pos(x, y);
        self.status(self.idle_state());
        info!("control is back on this machine");
    }

    /// Failsafe: stop forwarding immediately and tell the other machine to release everything.
    fn force_local(&self, h: &HookState) {
        if self.stop_forwarding(h) {
            warn!("failsafe (Ctrl+Alt+Shift+Q): local control restored");
        }
    }

    /// FORWARDING to LOCAL: unlock the cursor and have the other machine release everything.
    fn stop_forwarding(&self, h: &HookState) -> bool {
        if self.mode.compare_exchange(FORWARDING, LOCAL, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return false;
        }
        platform::unlock_cursor();
        send_tcp(h, Msg::ReleaseAll);
        self.status(self.idle_state());
        true
    }

    /// LOCAL to FORWARDING at `ratio` along the edge: the other machine takes over our input.
    fn start_forwarding(&self, h: &HookState, ratio: f32) {
        send_tcp(h, Msg::EnterScreen { ratio });
        if let Some(l) = &h.link {
            self.clip.push(&l.tcp); // read off the hook thread, sent after EnterScreen
        }
        self.mode.store(FORWARDING, Ordering::SeqCst);
        platform::lock_cursor();
        self.status(State::Forwarding);
        info!("controlling the other machine");
    }

    fn edge_crossing(&self) -> bool {
        self.settings.lock().unwrap().edge_crossing
    }

    /// The switch hotkey: hand control to the other machine, take it back, or take it from there.
    fn switch(&self, h: &HookState) {
        match self.mode.load(Ordering::SeqCst) {
            FORWARDING => {
                if self.stop_forwarding(h) {
                    info!("switch hotkey: control is back on this machine");
                }
            }
            CONTROLLED => self.take_back(h),
            _ => {
                let ratio = match h.last_pos {
                    Some((x, y)) => self.desk.lock().unwrap().ratio(self.edge(), x, y),
                    None => 0.5,
                };
                self.start_forwarding(h, ratio);
            }
        }
    }

    /// LOCAL mode: watch for the cursor reaching the edge; otherwise let input through.
    fn on_local(&self, h: &mut HookState, ev: &RawEvent) -> bool {
        match *ev {
            RawEvent::Move { x, y, .. } => {
                h.last_pos = Some((x, y));
                let edge = self.edge();
                let (at, ratio) = {
                    let desk = self.desk.lock().unwrap();
                    (desk.at(edge, x, y), desk.ratio(edge, x, y))
                };
                if at && self.edge_crossing() {
                    self.start_forwarding(h, ratio);
                    return true;
                }
            }
            RawEvent::Key { vk, down: true } => {
                h.local_keys.insert(vk);
            }
            RawEvent::Key { vk, down: false } => {
                h.local_keys.remove(&vk);
            }
            RawEvent::Button { button, down: true } => {
                h.local_buttons.insert(button);
            }
            RawEvent::Button { button, down: false } => {
                h.local_buttons.remove(&button);
            }
            RawEvent::Scroll { .. } => {}
        }
        false
    }

    /// FORWARDING mode: send everything to the other machine and swallow it here.
    fn on_forwarding(&self, h: &mut HookState, ev: &RawEvent) -> bool {
        match *ev {
            RawEvent::Move { dx, dy, .. } => {
                if dx != 0 || dy != 0 {
                    send_motion(h, [dx, dy, 0, 0]);
                }
            }
            RawEvent::Scroll { sx, sy } => send_motion(h, [0, 0, sx, sy]),
            RawEvent::Button { button, down } => {
                send_tcp(h, Msg::MouseButton { button, down });
                if !down && h.local_buttons.remove(&button) {
                    return false; // let the local UP through to avoid a stuck button
                }
            }
            RawEvent::Key { vk, down } => {
                send_tcp(h, Msg::Key { vk, down });
                if !down && h.local_keys.remove(&vk) {
                    return false; // let the local UP through to avoid a stuck key
                }
            }
        }
        true
    }

    /// CONTROLLED mode: real local input means the person here wants this machine back.
    fn wants_control_back(ev: &RawEvent) -> bool {
        match *ev {
            RawEvent::Move { dx, dy, .. } => dx.abs() + dy.abs() >= TAKEBACK_MOVE,
            RawEvent::Scroll { .. } => true,
            RawEvent::Button { down, .. } | RawEvent::Key { down, .. } => down,
        }
    }

    fn take_back(&self, h: &HookState) {
        if self.mode.compare_exchange(CONTROLLED, LOCAL, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return;
        }
        let (px, py) = *self.pos.lock().unwrap();
        let ratio = self.desk.lock().unwrap().ratio(self.edge(), px, py);
        send_tcp(h, Msg::LeaveScreen { ratio });
        let _ = self.jobs.send(Job::ReleaseInjected);
        self.status(self.idle_state());
        info!("local input detected: this machine took control back");
    }
}

impl HookHandler for Peer {
    fn capturing(&self) -> bool {
        self.mode.load(Ordering::SeqCst) == FORWARDING
    }

    fn on_event(&self, ev: &RawEvent) -> bool {
        let mut h = self.hook.lock().unwrap();

        if let RawEvent::Key { vk, down } = *ev {
            h.mods = update_mods(h.mods, vk, down);
            if is_failsafe(h.mods, vk, down) && self.mode.load(Ordering::SeqCst) == FORWARDING {
                self.force_local(&h);
                return true; // swallow the Q
            }
        }
        // Paused: everything passes through and the edge does not cross.
        if h.link.is_none() || !self.sharing.load(Ordering::SeqCst) {
            return false;
        }

        if let RawEvent::Key { vk, down: true } = *ev {
            let paused = self.hotkey_paused_until.load(Ordering::SeqCst) > self.epoch.elapsed().as_millis() as u64;
            let key = if paused { None } else { self.settings.lock().unwrap().switch_hotkey };
            if key.is_some_and(|k| k.pressed(h.mods, vk, true)) {
                self.switch(&h);
                return true; // swallow the key
            }
        }

        match self.mode.load(Ordering::SeqCst) {
            FORWARDING => self.on_forwarding(&mut h, ev),
            CONTROLLED => {
                if !Self::wants_control_back(ev) {
                    return false;
                }
                self.take_back(&h);
                self.on_local(&mut h, ev)
            }
            _ => self.on_local(&mut h, ev),
        }
    }
}

// ---------------------------------------------------------------- controlled side

impl Peer {
    /// The other machine's cursor crossed onto our screen.
    fn enter(&self, ratio: f32) {
        if !self.sharing.load(Ordering::SeqCst) {
            // Paused: hand control straight back so the other cursor is not left locked.
            send_tcp(&self.hook.lock().unwrap(), Msg::LeaveScreen { ratio });
            return;
        }
        if ignores_enter(self.mode.load(Ordering::SeqCst), self.wins_ties.load(Ordering::SeqCst)) {
            info!("both cursors crossed at the same moment: this side keeps control");
            return;
        }
        self.release_injected();
        let (x, y) = self.desk.lock().unwrap().place(self.edge(), ratio, self.inset());
        {
            let _h = self.hook.lock().unwrap();
            if self.mode.load(Ordering::SeqCst) == FORWARDING {
                // Both cursors crossed at the same moment: the other side wins.
                platform::unlock_cursor();
            }
            *self.pos.lock().unwrap() = (x, y);
            // Injected (and marked), so our own hook does not mistake it for local input.
            self.inj.move_to(x, y, 0, 0);
            self.mode.store(CONTROLLED, Ordering::SeqCst);
        }
        self.status(State::Controlled);
        info!("the other machine is controlling this one");
    }

    /// Injected cursor pushed out through our edge: hand control back.
    fn leave(&self, ratio: f32) {
        if self.mode.compare_exchange(CONTROLLED, LOCAL, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return;
        }
        self.release_injected();
        {
            let h = self.hook.lock().unwrap();
            send_tcp(&h, Msg::LeaveScreen { ratio });
            if let Some(l) = &h.link {
                self.clip.push(&l.tcp);
            }
        }
        self.status(self.idle_state());
        info!("control returned to the other machine");
    }

    /// The other machine used its failsafe.
    fn released(&self) {
        if self.mode.compare_exchange(CONTROLLED, LOCAL, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            self.release_injected();
            self.status(self.idle_state());
            info!("the other machine released control");
        }
    }

    fn controlled(&self) -> bool {
        self.mode.load(Ordering::SeqCst) == CONTROLLED
    }

    fn inject_key(&self, vk: u16, down: bool) {
        if !self.controlled() {
            return;
        }
        if let Some(seq) = self.ime_sequence(vk) {
            // 한/영, 한자: typed as a complete sequence on DOWN, never left held.
            if down {
                for &(k, d) in seq {
                    self.inj.key(k, d);
                }
            }
            return;
        }
        let mut held = self.held.lock().unwrap();
        if down {
            held.keys.insert(vk);
        } else {
            held.keys.remove(&vk);
        }
        self.inj.key(self.translate_key(vk), down);
    }

    fn inject_button(&self, button: Button, down: bool) {
        if !self.controlled() {
            return;
        }
        let mut held = self.held.lock().unwrap();
        if down {
            held.buttons.insert(button);
        } else {
            held.buttons.remove(&button);
        }
        self.inj.button(button, down);
    }

    /// Releases every key/button we pressed on behalf of the other machine.
    fn release_injected(&self) {
        let mut held = self.held.lock().unwrap();
        for vk in held.keys.drain() {
            self.inj.key(self.translate_key(vk), false);
        }
        for b in held.buttons.drain() {
            self.inj.button(b, false);
        }
    }

    /// Swaps modifier keys when the other machine runs a different OS.
    fn translate_key(&self, vk: u16) -> u16 {
        let keymap = &self.settings.lock().unwrap().keymap;
        match (self.peer_os(), Os::current()) {
            (Os::Windows, Os::MacOS) => remap_win_to_mac(vk, keymap),
            (Os::MacOS, Os::Windows) => remap_mac_to_win(vk, keymap),
            _ => vk,
        }
    }

    /// Korean IME keys from a Windows keyboard have no Mac key; they become a key sequence.
    fn ime_sequence(&self, vk: u16) -> Option<&'static [(u16, bool)]> {
        match (self.peer_os(), Os::current()) {
            (Os::Windows, Os::MacOS) => win_ime_key_to_mac(vk, &self.settings.lock().unwrap().keymap),
            _ => None,
        }
    }

    fn udp_loop(&self, udp: &UdpSocket) {
        platform::boost_thread_priority();
        let mut buf = [0u8; 64];
        loop {
            let (n, src) = match udp.recv_from(&mut buf) {
                Ok(v) => v,
                Err(e) => {
                    // Windows reports ICMP "port unreachable" from an earlier send as a recv error.
                    log::debug!("udp recv: {e}");
                    thread::sleep(Duration::from_millis(20));
                    continue;
                }
            };
            // A copy (no allocation) so the lock is not held while decrypting.
            let Some(rx) = *self.udp_rx.lock().unwrap() else { continue };
            if rx.ip != src.ip() {
                continue;
            }
            // Other sessions, forgeries and tampered packets all fail here.
            let Some(p) = udpcrypt::open(&rx.key, rx.session, &buf[..n]) else { continue };
            // Only authenticated datagrams (motion or the sealed keepalive) count as UDP
            // getting through; a spoofed packet cannot hide a firewall block.
            self.mark_udp_seen();
            // Only this thread advances `last_seq`; `connected()` resets it to 0 between sessions.
            let last = self.last_seq.load(Ordering::Acquire);
            if last & SEQ_VALID != 0 && !seq_newer(p.seq, last as u32) {
                continue; // reordered or duplicate
            }
            self.last_seq.store(SEQ_VALID | p.seq as u64, Ordering::Release);
            if self.controlled() {
                self.apply_motion(p.dx, p.dy, p.scroll_x, p.scroll_y);
            }
        }
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    fn mark_udp_seen(&self) {
        self.udp_seen.store(self.now_ms(), Ordering::Relaxed);
    }

    fn peer_os(&self) -> Os {
        if self.peer_os.load(Ordering::Relaxed) == os_code(Os::MacOS) {
            Os::MacOS
        } else {
            Os::Windows
        }
    }

    fn apply_motion(&self, dx: i32, dy: i32, sx: i32, sy: i32) {
        if sx != 0 || sy != 0 {
            let (ix, iy) = {
                let s = self.settings.lock().unwrap();
                (s.invert_scroll_x, s.invert_scroll_y)
            };
            let sx = if ix { -sx } else { sx };
            let sy = if iy { -sy } else { sy };
            self.inj.scroll(sx, sy);
        }
        if dx == 0 && dy == 0 {
            return;
        }
        let edge = self.edge();
        let mut pos = self.pos.lock().unwrap();
        let desk = self.desk.lock().unwrap();
        let (nx, ny) = desk.step(*pos, dx, dy);
        if desk.at(edge, nx, ny) && pushes_out(edge, dx, dy) && self.edge_crossing() {
            let ratio = desk.ratio(edge, nx, ny);
            drop(desk);
            drop(pos);
            self.leave(ratio);
            return;
        }
        drop(desk);
        *pos = (nx, ny);
        drop(pos);
        self.inj.move_to(nx, ny, dx, dy);
    }
}

/// Marks `Peer::last_seq` as holding a real sequence number.
const SEQ_VALID: u64 = 1 << 32;

fn edge_code(e: Edge) -> u8 {
    match e {
        Edge::Left => 0,
        Edge::Right => 1,
        Edge::Top => 2,
        Edge::Bottom => 3,
    }
}

fn edge_from_code(c: u8) -> Edge {
    match c {
        0 => Edge::Left,
        1 => Edge::Right,
        2 => Edge::Top,
        _ => Edge::Bottom,
    }
}

fn os_code(os: Os) -> u8 {
    match os {
        Os::Windows => 0,
        Os::MacOS => 1,
    }
}

/// True if a movement of (dx, dy) pushes outward through `edge`.
fn pushes_out(edge: Edge, dx: i32, dy: i32) -> bool {
    match edge {
        Edge::Left => dx < 0,
        Edge::Right => dx > 0,
        Edge::Top => dy < 0,
        Edge::Bottom => dy > 0,
    }
}

/// Which worker a `Blob*` message belongs to.
#[derive(Debug, PartialEq)]
enum Route {
    Image,
    File,
}

/// Why a `FilesOffer` is turned down right away: sharing is paused, or it is a copied file
/// list (`clip`) and clipboard sharing is off.
fn offer_refusal(sharing: bool, clipboard: bool, clip: bool) -> Option<&'static str> {
    (!sharing || (clip && !clipboard)).then_some("paused")
}

/// File transfers are told from clipboard images by their id (`protocol::FILE_ID_BIT`) and,
/// for the first message, by the kind they announce.
fn route(m: &Msg) -> Route {
    use crate::protocol::{is_file_id, BlobKind};
    match m {
        Msg::BlobStart { kind: BlobKind::File { .. }, .. } => Route::File,
        Msg::FilesOffer { .. } | Msg::FilesReply { .. } | Msg::FilesDone { .. } | Msg::FilesCancel { .. } => {
            Route::File
        }
        Msg::BlobStart { .. } => Route::Image,
        Msg::BlobChunk { id, .. } | Msg::BlobAck { id, .. } | Msg::BlobEnd { id } | Msg::BlobCancel { id } => {
            if is_file_id(*id) {
                Route::File
            } else {
                Route::Image
            }
        }
        _ => Route::Image,
    }
}

fn send_tcp(h: &HookState, msg: Msg) {
    if let Some(l) = &h.link {
        let _ = l.tcp.send(msg);
    }
}

fn send_motion(h: &HookState, m: [i32; 4]) {
    if let Some(l) = &h.link {
        let _ = l.motion.send(m);
    }
}

/// Sent every `KEEPALIVE_INTERVAL` as a sealed zero-motion packet: opens the return path
/// through stateful firewalls and tells the receiver our UDP gets through.
const KEEPALIVE_MOTION: [i32; 4] = [0; 4];

/// The UDP send key and its sequence counter, owned together so a sequence number is never
/// sealed twice under one key.
struct UdpTx {
    key: [u8; 32],
    session: u32,
    seq: u32,
}

impl UdpTx {
    fn new(key: [u8; 32], session: u32) -> UdpTx {
        UdpTx { key, session, seq: 0 }
    }

    /// Seals the next packet into `out`. `None` once the sequence space is used up: the
    /// session must end so a new handshake brings fresh keys.
    fn seal(&mut self, m: [i32; 4], out: &mut [u8; 64]) -> Option<usize> {
        let seq = self.seq.checked_add(1)?;
        let pkt = MotionPacket { session: self.session, seq, dx: m[0], dy: m[1], scroll_x: m[2], scroll_y: m[3] };
        let n = udpcrypt::seal(&self.key, self.session, seq, &pkt, out)?;
        self.seq = seq;
        Some(n)
    }
}

/// Sends our mouse movement to the other machine: over UDP normally, over TCP while the
/// other machine reports that our UDP does not reach it. Also sends the UDP keepalive.
struct MotionSender {
    udp: Arc<UdpSocket>,
    dest: SocketAddr,
    tx: UdpTx,
    tcp: Sender<Msg>,
    over_tcp: Arc<AtomicBool>,
    /// Ends the session (shuts the TCP stream down); `conn` then re-handshakes.
    close: Closer,
}

impl MotionSender {
    /// Blocks for the first queued motion, merges everything already queued, sends ONE
    /// packet. Latency-neutral (no timer), but caps the packet rate when the mouse polls at
    /// 1-8 kHz. Ends when the session's link is dropped, or when the UDP sequence space
    /// runs out (then it ends the session too).
    fn run(mut self, rx: Receiver<[i32; 4]>) {
        platform::boost_thread_priority();
        // A sealed packet is up to 8 header + 30 body + 16 tag = 54 bytes.
        let mut buf = [0u8; 64];
        if !self.send(KEEPALIVE_MOTION, &mut buf) {
            return;
        }
        loop {
            let mut acc = match rx.recv_timeout(KEEPALIVE_INTERVAL) {
                Ok(m) => m,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !self.send(KEEPALIVE_MOTION, &mut buf) {
                        return;
                    }
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            };
            while let Ok(m) = rx.try_recv() {
                for i in 0..4 {
                    acc[i] = acc[i].saturating_add(m[i]);
                }
            }
            if self.over_tcp.load(Ordering::Relaxed) {
                let _ = self.tcp.send(Msg::Motion { dx: acc[0], dy: acc[1], scroll_x: acc[2], scroll_y: acc[3] });
                continue;
            }
            if !self.send(acc, &mut buf) {
                return;
            }
        }
    }

    /// Seals and sends one packet. `false` (session closed) once the sequence numbers run out.
    fn send(&mut self, m: [i32; 4], buf: &mut [u8; 64]) -> bool {
        match self.tx.seal(m, buf) {
            Some(n) => {
                let _ = self.udp.send_to(&buf[..n], self.dest);
                true
            }
            None => {
                warn!("UDP sequence numbers used up: reconnecting for fresh keys");
                (self.close)();
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob_messages_are_routed_by_kind_and_id() {
        use crate::protocol::{BlobKind, FILE_ID_BIT};
        let file = BlobKind::File { batch: 0, path: "a".into() };
        assert_eq!(route(&Msg::BlobStart { id: FILE_ID_BIT | 1, kind: file, len: 1 }), Route::File);
        assert_eq!(route(&Msg::BlobStart { id: 1, kind: BlobKind::ClipboardImage, len: 1 }), Route::Image);
        for m in [
            Msg::FilesOffer { batch: 1, root: None, count: 1, total: 1, empty_dirs: vec![], clip: false },
            Msg::FilesReply { batch: 1, accept: true, reason: None },
            Msg::FilesDone { batch: 1, sent: 1, failed: 0 },
            Msg::FilesCancel { batch: 1, reason: None },
        ] {
            assert_eq!(route(&m), Route::File, "{m:?}");
        }
        for id in [FILE_ID_BIT | 7, FILE_ID_BIT] {
            assert_eq!(route(&Msg::BlobChunk { id, data: vec![] }), Route::File);
            assert_eq!(route(&Msg::BlobAck { id, received: 0 }), Route::File);
            assert_eq!(route(&Msg::BlobEnd { id }), Route::File);
            assert_eq!(route(&Msg::BlobCancel { id }), Route::File);
        }
        for id in [1, 7, 0x7fff_ffff] {
            assert_eq!(route(&Msg::BlobChunk { id, data: vec![] }), Route::Image);
            assert_eq!(route(&Msg::BlobAck { id, received: 0 }), Route::Image);
            assert_eq!(route(&Msg::BlobEnd { id }), Route::Image);
            assert_eq!(route(&Msg::BlobCancel { id }), Route::Image);
        }
    }

    #[test]
    fn a_file_offer_is_refused_while_the_part_it_belongs_to_is_off() {
        assert_eq!(offer_refusal(true, true, false), None);
        assert_eq!(offer_refusal(true, true, true), None);
        assert_eq!(offer_refusal(false, true, false), Some("paused"), "sharing paused");
        assert_eq!(offer_refusal(true, false, false), None, "files you send by hand do not need the clipboard");
        assert_eq!(offer_refusal(true, false, true), Some("paused"), "a copied list needs clipboard sharing");
    }

    #[test]
    fn takeback_needs_real_input() {
        let mv = |dx, dy| RawEvent::Move { x: 0, y: 0, dx, dy };
        assert!(!Peer::wants_control_back(&mv(1, 1))); // jitter
        assert!(Peer::wants_control_back(&mv(3, 0)));
        assert!(Peer::wants_control_back(&RawEvent::Key { vk: 0x41, down: true }));
        assert!(!Peer::wants_control_back(&RawEvent::Key { vk: 0x41, down: false }));
        assert!(Peer::wants_control_back(&RawEvent::Button { button: Button::Left, down: true }));
    }

    #[test]
    fn display_change_is_detected_only_when_screens_differ() {
        let one = vec![Rect { x: 0, y: 0, w: 1920, h: 1080 }];
        let cur = Desktop::new(one.clone());
        assert!(changed_desktop(&cur, one.clone()).is_none());
        let two = vec![one[0], Rect { x: 1920, y: 0, w: 2560, h: 1440 }];
        let new = changed_desktop(&cur, two).expect("a second display was added");
        assert_eq!(new.screens.len(), 2);
        assert!(changed_desktop(&new, new.screens.clone()).is_none());
    }

    #[test]
    fn simultaneous_crossing_has_exactly_one_winner() {
        // Both sides forwarding and receiving EnterScreen: only the tie winner ignores it.
        assert!(ignores_enter(FORWARDING, true));
        assert!(!ignores_enter(FORWARDING, false));
        // Without a conflict the request is always accepted.
        for wins in [true, false] {
            assert!(!ignores_enter(LOCAL, wins));
            assert!(!ignores_enter(CONTROLLED, wins));
        }
    }

    #[test]
    fn leaves_only_when_pushing_out() {
        assert!(pushes_out(Edge::Left, -1, 0));
        assert!(!pushes_out(Edge::Left, 1, 0));
        assert!(pushes_out(Edge::Bottom, 0, 2));
        assert!(!pushes_out(Edge::Top, 5, 0));
    }

    #[test]
    fn udp_tx_refuses_past_limit() {
        let key = [1u8; 32];
        let mut tx = UdpTx::new(key, 9);
        let mut out = [0u8; 64];
        let n = tx.seal([1, 2, 3, 4], &mut out).unwrap();
        assert_eq!(udpcrypt::open(&key, 9, &out[..n]).unwrap().seq, 1);
        tx.seq = udpcrypt::SEQ_LIMIT - 2;
        let worst = [i32::MIN; 4];
        assert!(tx.seal(worst, &mut out).unwrap() <= 64);
        assert_eq!(tx.seal(worst, &mut out), None);
        assert_eq!(tx.seal(worst, &mut out), None);
        assert_eq!(tx.seq, udpcrypt::SEQ_LIMIT - 1, "a refused seq must not be consumed");
    }

    #[test]
    fn motion_sender_ends_session_when_seq_exhausted() {
        let udp = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let dest = UdpSocket::bind("127.0.0.1:0").unwrap();
        dest.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        let closed = Arc::new(AtomicBool::new(false));
        let c = closed.clone();
        let (tcp, tcp_rx) = mpsc::channel();
        let mut tx = UdpTx::new([1; 32], 9);
        // The opening keepalive takes the last sequence number; the motion then has none.
        tx.seq = udpcrypt::SEQ_LIMIT - 2;
        let sender = MotionSender {
            udp,
            dest: dest.local_addr().unwrap(),
            tx,
            tcp,
            over_tcp: Arc::new(AtomicBool::new(false)),
            close: Arc::new(move || c.store(true, Ordering::SeqCst)),
        };
        let (mtx, mrx) = mpsc::channel();
        mtx.send([5, 0, 0, 0]).unwrap();
        // Returns although `mtx` is still alive: the exhausted sequence ended it.
        let (done, finished) = mpsc::channel();
        thread::spawn(move || {
            sender.run(mrx);
            let _ = done.send(());
        });
        assert!(finished.recv_timeout(Duration::from_secs(3)).is_ok(), "sender kept running after seq ran out");
        assert!(closed.load(Ordering::SeqCst));
        let mut b = [0u8; 64];
        let (n, _) = dest.recv_from(&mut b).unwrap();
        // The keepalive is sealed (a spoofed one cannot fake UDP reachability): zero motion.
        let p = udpcrypt::open(&[1; 32], 9, &b[..n]).expect("sealed keepalive");
        assert_eq!((p.seq, p.dx, p.dy, p.scroll_x, p.scroll_y), (udpcrypt::SEQ_LIMIT - 1, 0, 0, 0, 0));
        assert!(dest.recv_from(&mut b).is_err(), "no motion packet may be sent");
        assert!(tcp_rx.try_recv().is_err(), "and nothing over TCP either");
        drop(mtx);
    }
}

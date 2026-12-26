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
//! CONTROLLED --(injected cursor pushed out of `edge`)-> LOCAL      (LeaveScreen sent, and
//!                                                       DragStart if it drags files)
//! CONTROLLED --(own physical input)------------------> LOCAL       (LeaveScreen sent: take back)
//! CONTROLLED --(ReleaseAll received)-----------------> LOCAL
//! any        --(connection lost)---------------------> LOCAL
//! ```
//!
//! Connections (discovery, pairing, the encrypted channel) live in `conn`, which hands each
//! authenticated session to this engine through `EngineLink`. Motion goes over UDP sealed
//! with `udpcrypt`; everything else over the Noise channel.
//!
//! A Windows desktop switch (UAC prompt, lock screen) can swallow key and button releases, so
//! everything held for the other side of a crossing is released (`on_desktop_changed`).
//!
//! Files dragged over from the other machine are dragged on here by `drag`, which then owns the
//! left button. While it waits for them the cursor is held, also in `LOCAL`.
//!
//! With the left button held here, a crossing first asks the sharing what is dragged (`source`).
//! If it is files, Esc ends the drag here once their list is read, and they go over. Files that
//! cannot go stay, and the user is told. Without files, or word of any in time, only the control goes over.
//!
//! The same goes for a cursor pushed out of a controlled machine with the injected left button
//! down: the files go back with the control, and the mouse that is still held drags them on. Any
//! other end of control gives such a drag up, with Esc before the button is let go.
//!
//! Our own injected events never reach `on_event` (Windows flags them as injected, the
//! macOS backend marks them), so only real local input can take control back.

mod drag;
mod source;

use self::drag::{Cursor, DragEngine, Injection, Job, Local, VK_ESCAPE};
use self::source::{Over, Source, Step};
use crate::config::Settings;
use crate::conn::{Closer, EngineLink, SessionInfo};
use crate::dragstate::{Action, Input};
use crate::input::{
    is_failsafe, update_mods, Button, Desktop, Edge, HookHandler, RawEvent, Rect, MOD_ALT, MOD_CTRL, MOD_SHIFT,
};
use crate::ipc::{BatchResult, Event, FileDir, State};
use crate::keymap::{remap_mac_to_win, remap_win_to_mac, win_ime_key_to_mac};
use crate::platform::{self, Injector};
use crate::protocol::{seq_newer, DragItem, MotionPacket, Msg, Os};
use crate::share::{DragOut, Found, Refused, Share, ShareCmd, ShareOut};
use crate::udpcrypt;
use log::{info, warn};
use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, Once};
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
    /// Number of this connection (`gen`); what the sharing made for another one is not sent.
    epoch: u64,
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
    /// Keys/buttons the other machine holds because we forwarded their DOWN.
    sent: Sent,
    /// Files dragged on this machine: by its own mouse, or while controlled by the other one's.
    source: Source,
    /// This machine's left button is down, and the system does not know: the press was forwarded.
    owed_left: bool,
    /// The other machine has just handed control back: a `DragStart` now is for this mouse.
    returned: bool,
}

#[derive(Default)]
struct Sent {
    keys: HashSet<u16>,
    buttons: HashSet<Button>,
}

impl Sent {
    /// Notes a key or button message on its way to the other machine.
    fn record(&mut self, m: &Msg) {
        match *m {
            Msg::Key { vk, down: true } => {
                self.keys.insert(vk);
            }
            Msg::Key { vk, down: false } => {
                self.keys.remove(&vk);
            }
            Msg::MouseButton { button, down: true } => {
                self.buttons.insert(button);
            }
            Msg::MouseButton { button, down: false } => {
                self.buttons.remove(&button);
            }
            _ => {}
        }
    }
}

impl HookState {
    /// This machine's left button. Whether the system must not see it: a release whose press it
    /// did not see could drop files that are not there yet.
    fn left_button(&mut self, down: bool, mode: u8) -> bool {
        if down {
            (self.owed_left, self.returned) = (false, false);
            return false;
        }
        // Whatever becomes of the event: a missed release would later take old files over.
        self.source.end();
        std::mem::take(&mut self.owed_left) && mode != FORWARDING
    }

    /// A `DragStart` came: whether it hands files to this machine's mouse, and if so whether its
    /// button is up already.
    fn pulled(&mut self, mode: u8) -> Option<bool> {
        (std::mem::take(&mut self.returned) && mode == LOCAL).then_some(!self.owed_left)
    }

    /// A desktop switch: returns what to send the other machine. `local_keys` and
    /// `local_buttons` stay, as the UP of what went down locally must still get through.
    fn at_desktop_change(&mut self, mode: u8) -> Vec<Msg> {
        self.mods = 0;
        (self.owed_left, self.returned) = (false, false);
        // The release of the button may be missed: the files must not be dropped by a later one.
        let carrying = self.source.carrying();
        self.source.end();
        if mode != FORWARDING {
            return Vec::new();
        }
        let mut msgs = release_sent(&mut self.sent);
        if carrying {
            msgs.push(Msg::DragCancel);
        }
        msgs
    }
}

/// Whether `vk` going `down` makes Ctrl+Alt+Del, with the keys `held` already: once per press
/// of Delete.
fn is_secure_attention(held: &HashSet<u16>, vk: u16, down: bool) -> bool {
    const DELETE: u16 = 0x2E;
    let any = |keys: [u16; 3]| keys.iter().any(|k| held.contains(k));
    down && vk == DELETE && !held.contains(&DELETE) && any([0x11, 0xA2, 0xA3]) && any([0x12, 0xA4, 0xA5])
}

/// The keys to let go of for `mods` (`HookState::mods`), which does not tell left from right.
fn modifier_keys(mods: u8) -> Vec<u16> {
    let keys = [(MOD_CTRL, [0xA2, 0xA3]), (MOD_ALT, [0xA4, 0xA5]), (MOD_SHIFT, [0xA0, 0xA1])];
    keys.into_iter().filter(|(bit, _)| mods & bit != 0).flat_map(|(_, keys)| keys).collect()
}

/// The messages that release everything in `sent`, which is left empty. What the left button may
/// be dragging over there is cancelled first.
fn release_sent(sent: &mut Sent) -> Vec<Msg> {
    let keys = sent.keys.drain().map(|vk| Msg::Key { vk, down: false });
    let escape = [true, false].map(|down| Msg::Key { vk: VK_ESCAPE, down });
    let escape = escape.into_iter().filter(|_| sent.buttons.contains(&Button::Left));
    let mut msgs: Vec<Msg> = keys.chain(escape).collect();
    msgs.extend(sent.buttons.drain().map(|button| Msg::MouseButton { button, down: false }));
    msgs
}

/// What the other machine is told when control goes over or back (`first`), with files or without.
fn start_messages(first: Msg, items: Option<Vec<DragItem>>) -> Vec<Msg> {
    let drag = items.map(|items| Msg::DragStart { items });
    [first].into_iter().chain(drag).collect()
}

/// What the sharing is told after `start_messages`. The clipboard comes last: its files would
/// keep the dragged ones from being sent.
fn start_commands(paths: Option<Vec<String>>, paused: bool) -> Vec<ShareCmd> {
    let drag = paths.map(|paths| ShareCmd::DragSend { paths, paused });
    drag.into_iter().chain([ShareCmd::Push]).collect()
}

/// What the user is told of files that were dragged over and stay here.
fn refusal(Refused { name, reason }: Refused) -> Event {
    let result = BatchResult::Failed { reason };
    let dir = FileDir::Send;
    Event::Batch { dir, name, folder: false, count: 0, ok: 0, failed: 0, result, clip: false, drag: true }
}

/// The keys that end an OS drag: Esc, once the `held` keys and those of `mods` are let go. With
/// Ctrl or Alt down Windows takes Esc for itself, and the drag would go on.
fn escape_keys(held: impl IntoIterator<Item = u16>, mods: u8) -> Vec<(u16, bool)> {
    let up = held.into_iter().chain(modifier_keys(mods)).map(|vk| (vk, false));
    up.chain([(VK_ESCAPE, true), (VK_ESCAPE, false)]).collect()
}

/// Keys/buttons we injected on behalf of the other machine and have not released yet.
#[derive(Default)]
struct Held {
    keys: HashSet<u16>,
    buttons: HashSet<Button>,
    /// Released by the last desktop switch. The desktop we switched away from may still hold
    /// them, so they are released once more at the next one.
    released_keys: HashSet<u16>,
    released_buttons: HashSet<Button>,
}

impl Held {
    fn key(&mut self, vk: u16, down: bool) {
        if down {
            self.keys.insert(vk);
            self.released_keys.remove(&vk);
        } else {
            self.keys.remove(&vk);
        }
    }

    fn button(&mut self, button: Button, down: bool) {
        if down {
            self.buttons.insert(button);
            self.released_buttons.remove(&button);
        } else {
            self.buttons.remove(&button);
        }
    }

    /// A desktop switch: returns the keys and buttons to send UP now. While `controlled`, that
    /// includes everything held, which is remembered for the next switch.
    fn at_desktop_change(&mut self, controlled: bool) -> (Vec<u16>, Vec<Button>) {
        let mut keys = std::mem::take(&mut self.released_keys);
        let mut buttons = std::mem::take(&mut self.released_buttons);
        if controlled {
            self.released_keys = std::mem::take(&mut self.keys);
            self.released_buttons = std::mem::take(&mut self.buttons);
            keys.extend(&self.released_keys);
            buttons.extend(&self.released_buttons);
        }
        (keys.into_iter().collect(), buttons.into_iter().collect())
    }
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
    cursor: Arc<Mutex<Cursor>>,
    /// Files dragged over from the other machine.
    drag: DragEngine,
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
    /// Clipboard sharing is on; decides what a `FilesOffer` gets (`offer_refusal`).
    clipboard_on: AtomicBool,
    /// Clipboard and file transfers. What it sends back reaches us in `share_out`.
    share: Arc<dyn Share>,
    jobs: Sender<Job>,
}

impl Peer {
    /// Creates the engine and its job thread. The caller runs `platform::run_hook` with it
    /// and hands it to `conn::run` as the `EngineLink`.
    pub fn new(
        settings: Arc<Mutex<Settings>>,
        events: Sender<Event>,
        share: Arc<dyn Share>,
    ) -> std::io::Result<Arc<Peer>> {
        let desk = Desktop::new(platform::screens());
        let (edge, clipboard) = {
            let s = settings.lock().unwrap();
            (s.peer.as_ref().map(|p| p.edge).unwrap_or(Edge::Right), s.clipboard)
        };
        info!("displays {:?}", desk.screens);
        let (jobs, job_rx) = mpsc::channel();
        let cursor = Arc::new(Mutex::new(Cursor::default()));
        let peer = Arc::new(Peer {
            drag: DragEngine::new(cursor.clone(), share.clone(), jobs.clone()),
            cursor,
            inj: Injector::new(),
            clipboard_on: AtomicBool::new(clipboard),
            share,
            settings,
            events,
            edge: AtomicU8::new(edge_code(edge)),
            sharing: AtomicBool::new(true),
            hotkey_paused_until: AtomicU64::new(0),
            desk: Mutex::new(desk),
            mode: AtomicU8::new(LOCAL),
            hook: Mutex::new(HookState::default()),
            held: Mutex::new(Held::default()),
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
            p.drag.work(job_rx, |injection| match injection {
                Injection::ReleaseInjected => p.release_injected(true),
                Injection::GiveUp(probe) => p.give_up(probe),
                Injection::Drag(action) => p.inject_drag(action),
                Injection::Place(x, y) => {
                    platform::thaw_cursor();
                    p.inj.move_to(x, y, 0, 0);
                }
                Injection::PlaceHeld(x, y) => {
                    platform::refreeze_cursor(x, y);
                    p.inj.move_to(x, y, 0, 0);
                }
                Injection::Freeze(x, y) => platform::freeze_cursor(x, y),
            });
        })?;
        Ok(peer)
    }

    /// What the sharing sends back: for the other machine (dropped when there is no link), or
    /// for the GUI.
    pub fn share_out(&self, out: ShareOut) {
        match out {
            ShareOut::ToPeer(epoch, m) => send_shared(&self.hook.lock().unwrap(), epoch, m),
            ShareOut::Event(e) => {
                let _ = self.events.send(e);
            }
            ShareOut::Drag(DragOut::Dragging(probe, name)) => self.dragging(probe, name),
            ShareOut::Drag(DragOut::Listed(probe)) => {
                self.end_drag(probe);
            }
            ShareOut::Drag(DragOut::Probed(probe, found)) => self.probed(probe, found),
            ShareOut::Drag(d) => self.drag.share_out(d),
        }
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
        self.0.clipboard_on.store(on, Ordering::SeqCst);
        self.0.share.send(ShareCmd::Enabled(on));
    }

    fn send_files(&self, paths: Vec<String>, folder: bool) {
        self.0.send_files(paths, folder)
    }

    fn cancel_files(&self) {
        self.0.share.send(ShareCmd::CancelFiles)
    }

    fn secure_attention(&self) {
        self.0.send_secure_attention()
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
        self.share.send(ShareCmd::Reset);
        self.share.send(ShareCmd::Abort("not_connected".into()));
        self.share.send(ShareCmd::Side(s.wins_ties));
        self.share.send(ShareCmd::Link(Some(gen)));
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
        self.hook.lock().unwrap().link = Some(Link { tcp: s.tcp, motion: mtx, epoch: gen });
        info!("connected ({:?}); move the cursor to the {:?} edge to cross over", s.peer_os, s.edge);
    }

    fn on_msg(&self, m: Msg) {
        match m {
            Msg::EnterScreen { ratio } => self.enter(ratio),
            Msg::LeaveScreen { ratio } => self.return_local(ratio),
            Msg::ReleaseAll => self.released(),
            Msg::SecureAttention => self.raise_secure_attention(),
            Msg::Key { vk, down } => self.inject_key(vk, down),
            Msg::MouseButton { button, down } => self.inject_button(button, down),
            Msg::Clipboard { .. } | Msg::ClipboardRich { .. } => self.share.send(ShareCmd::Peer(m)),
            Msg::BlobStart { .. }
            | Msg::BlobChunk { .. }
            | Msg::BlobAck { .. }
            | Msg::BlobEnd { .. }
            | Msg::BlobCancel { .. }
            | Msg::FilesOffer { .. }
            | Msg::FilesReply { .. }
            | Msg::FilesDone { .. }
            | Msg::FilesCancel { .. } => self.on_blob(m),
            // The engine's alone: the sharing hears of a drag through `ShareCmd`.
            Msg::DragStart { items } => self.drag_start(items),
            Msg::DragCancel => self.drag.peer_cancel(),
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

    /// The other machine's mouse drags files on here, or this one's does, which control has just
    /// come back to.
    fn drag_start(&self, items: Vec<DragItem>) {
        let mut h = self.hook.lock().unwrap();
        let sharing = || self.sharing.load(Ordering::SeqCst);
        if let Some(released) = h.pulled(self.mode.load(Ordering::SeqCst)) {
            let desk = self.desk.lock().unwrap();
            // Known since control came back (`return_local`).
            let at = desk.step(h.last_pos.unwrap_or_default(), 0, 0);
            drop(desk);
            self.drag.pull(items, at, released, || h.link.is_some() && sharing());
        } else {
            drop(h);
            self.drag.start(items, || self.controlled() && sharing());
        }
    }

    /// A `Blob*` or `Files*` message: refused here or handed to the sharing.
    fn on_blob(&self, m: Msg) {
        let sharing = self.sharing.load(Ordering::SeqCst);
        // Paused: refuse, so the other side does not wait for an answer.
        match m {
            Msg::BlobStart { id, .. } if !sharing => {
                send_tcp(&self.hook.lock().unwrap(), Msg::BlobCancel { id });
                return;
            }
            Msg::FilesOffer { batch, clip, .. } => {
                if let Some(why) = offer_refusal(sharing, self.clipboard_on.load(Ordering::SeqCst), clip) {
                    let reply = Msg::FilesReply { batch, accept: false, reason: Some(why.into()) };
                    send_tcp(&self.hook.lock().unwrap(), reply);
                    return;
                }
            }
            _ => {}
        }
        self.share.send(ShareCmd::Peer(m));
    }

    fn send_files(&self, paths: Vec<String>, folder: bool) {
        let paused = !self.sharing.load(Ordering::SeqCst);
        self.share.send(ShareCmd::SendFiles { paths, folder, paused });
    }

    fn send_secure_attention(&self) {
        if self.sharing.load(Ordering::SeqCst) {
            send_tcp(&self.hook.lock().unwrap(), Msg::SecureAttention);
        }
    }

    /// The other machine asked for this one's Ctrl+Alt+Del screen, by the menu or the keys.
    fn raise_secure_attention(&self) {
        let wanted = self.sharing.load(Ordering::SeqCst);
        // Only Windows has the screen, and only the service may raise it.
        #[cfg(windows)]
        if wanted {
            if let Err(e) = crate::win::service::request_secure_attention() {
                warn!("Ctrl+Alt+Del needs the LocalKVM service (the installed app with its setting on): {e:#}");
            }
        }
        #[cfg(not(windows))]
        let _ = wanted;
    }

    fn set_sharing(&self, on: bool) {
        self.sharing.store(on, Ordering::SeqCst);
        if on {
            return;
        }
        self.drag.step(Input::Cancel);
        // Paused: nothing may keep moving in either direction.
        self.share.send(ShareCmd::Abort("paused".into()));
        let mut h = self.hook.lock().unwrap();
        h.source.end();
        match self.mode.load(Ordering::SeqCst) {
            FORWARDING => self.force_local(&h),
            CONTROLLED => self.take_back(&mut h),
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
        self.share.send(ShareCmd::Abort("not_connected".into()));
        self.share.send(ShareCmd::Link(None));
        let prev = {
            let mut h = self.hook.lock().unwrap();
            h.link = None;
            h.returned = false;
            h.source.end();
            self.mode.swap(LOCAL, Ordering::SeqCst)
        };
        self.drag.disconnected();
        match prev {
            FORWARDING => {
                platform::unlock_cursor();
                warn!("connection lost while controlling the other machine: local control restored");
            }
            CONTROLLED => self.release_injected(true),
            _ => {}
        }
        // The process may be about to exit, and must not leave a drag's button down.
        self.drag.flush();
    }
}

// ---------------------------------------------------------------- forwarding side

impl Peer {
    /// The other machine says control comes back here (cursor left its screen, or its
    /// own input took over).
    fn return_local(&self, ratio: f32) {
        let mut h = self.hook.lock().unwrap();
        if self.mode.compare_exchange(FORWARDING, LOCAL, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return;
        }
        let (x, y) = self.desk.lock().unwrap().place(self.edge(), ratio, self.inset());
        platform::unlock_cursor();
        platform::set_cursor_pos(x, y);
        h.last_pos = Some((x, y));
        h.returned = true;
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

    /// The cursor or the hotkey crosses at `ratio`: whether control goes over now, or only once
    /// it is known what is dragged here.
    fn cross(&self, h: &mut HookState, ratio: f32, hotkey: bool) -> bool {
        let over = self.ask_source(h, ratio, hotkey);
        let crosses = over.is_some();
        if let Some(over) = over {
            self.start_forwarding(h, over);
        }
        crosses
    }

    /// How control goes over (or back) at `ratio` now; `None` while the crossing waits for word
    /// of what is dragged here. `probed` or `give_up` then goes on with it.
    fn ask_source(&self, h: &mut HookState, ratio: f32, hotkey: bool) -> Option<Over> {
        match h.source.cross(ratio, hotkey, Instant::now()) {
            Step::Cross => return Some(h.source.unanswered(ratio)),
            Step::Probe => self.share.send(ShareCmd::DragProbe(h.source.number())),
            // This may be the hook thread: the Esc is not for it.
            Step::EndDrag => {
                let _ = self.jobs.send(Job::GiveUp(h.source.number()));
            }
            Step::Wait => {}
        }
        None
    }

    /// Whether a crossing that waited may go on: over from here, or back while controlled.
    fn may_cross(&self, h: &HookState) -> bool {
        let free = match self.mode.load(Ordering::SeqCst) {
            LOCAL => !self.drag.busy(),
            mode => mode == CONTROLLED,
        };
        free && h.link.is_some() && self.sharing.load(Ordering::SeqCst)
    }

    /// The crossing that waited goes on.
    fn go_over(&self, mut h: MutexGuard<HookState>, over: Over) {
        if self.mode.load(Ordering::SeqCst) == CONTROLLED {
            self.leave(h, over);
        } else {
            self.start_forwarding(&mut h, over);
        }
    }

    /// Files are dragged here. Their drag goes on until their list is read.
    fn dragging(&self, probe: u64, name: String) {
        let late = self.hook.lock().unwrap().source.dragging(probe, name, Instant::now());
        if let Some(refused) = late {
            self.inject_escape();
            let _ = self.events.send(refusal(refused));
        }
    }

    /// Ends the drag here, whether or not its files can go over: the button's release would drop
    /// them here. Neither on the hook thread nor under its lock.
    fn end_drag(&self, probe: u64) -> bool {
        // Its own statement: the lock must be free again for the Esc.
        let end = self.hook.lock().unwrap().source.end_drag(probe, Instant::now());
        if end {
            self.inject_escape();
            self.hook.lock().unwrap().source.ended(probe);
        }
        end
    }

    /// The answer to a probe: the crossing that waited for it goes on.
    fn probed(&self, probe: u64, found: Found) {
        let mut h = self.hook.lock().unwrap();
        let may_cross = self.may_cross(&h);
        if let Some(over) = h.source.answered(probe, found, may_cross, Instant::now()) {
            self.go_over(h, over);
        }
    }

    /// The list of the files does not come: control goes over without them.
    fn give_up(&self, probe: u64) {
        if !self.end_drag(probe) {
            return; // it came after all
        }
        let mut h = self.hook.lock().unwrap();
        let may_cross = self.may_cross(&h);
        if let Some(over) = h.source.given_up(probe, may_cross) {
            self.go_over(h, over);
        }
    }

    /// LOCAL to FORWARDING: the other machine takes over our input, and drags the files on.
    fn start_forwarding(&self, h: &mut HookState, over: Over) {
        h.sent = Sent::default(); // the other machine released everything when we last left
        h.returned = false;
        h.source.crossed(over.files.is_some());
        self.hand_over(h, Msg::EnterScreen { ratio: over.ratio }, over);
        self.mode.store(FORWARDING, Ordering::SeqCst);
        platform::lock_cursor();
        self.status(State::Forwarding);
        info!("controlling the other machine");
    }

    /// Sends `first`, which hands control to the other machine, and what goes with it.
    fn hand_over(&self, h: &HookState, first: Msg, over: Over) {
        let Over { files, refused, .. } = over;
        let (paths, items) = files.map(|f| (f.paths, f.items)).unzip();
        for msg in start_messages(first, items) {
            send_tcp(h, msg);
        }
        if h.link.is_some() {
            // Read off the hook thread, and sent after these messages.
            for cmd in start_commands(paths, !self.sharing.load(Ordering::SeqCst)) {
                self.share.send(cmd);
            }
        }
        if let Some(refused) = refused {
            let _ = self.events.send(refusal(refused));
        }
    }

    fn edge_crossing(&self) -> bool {
        self.settings.lock().unwrap().edge_crossing
    }

    /// The switch hotkey: hand control to the other machine, take it back, or take it from there.
    fn switch(&self, h: &mut HookState) {
        match self.mode.load(Ordering::SeqCst) {
            FORWARDING => {
                if self.stop_forwarding(h) {
                    info!("switch hotkey: control is back on this machine");
                }
            }
            CONTROLLED => self.take_back(h),
            _ if self.drag.busy() => {} // as at the edge
            _ => {
                let ratio = match h.last_pos {
                    Some((x, y)) => self.desk.lock().unwrap().ratio(self.edge(), x, y),
                    None => 0.5,
                };
                self.cross(h, ratio, true);
            }
        }
    }

    /// LOCAL mode: watch for the cursor reaching the edge; otherwise let input through.
    fn on_local(&self, h: &mut HookState, ev: &RawEvent) -> bool {
        match *ev {
            RawEvent::Move { x, y, .. } => {
                h.last_pos = Some((x, y));
                let edge = self.edge();
                let (at, off, ratio) = {
                    let desk = self.desk.lock().unwrap();
                    (desk.at(edge, x, y), off_edge(&desk, edge, x, y), desk.ratio(edge, x, y))
                };
                if off {
                    h.source.left_edge();
                }
                // Crossing moves the cursor, which a drop still needs where it is.
                if at && self.edge_crossing() && !self.drag.busy() {
                    return self.cross(h, ratio, false);
                }
            }
            RawEvent::Key { vk, down: true } => {
                h.local_keys.insert(vk);
                if vk == VK_ESCAPE && h.source.escape(Instant::now()) {
                    self.share.send(ShareCmd::DragArm);
                }
            }
            RawEvent::Key { vk, down: false } => {
                h.local_keys.remove(&vk);
            }
            RawEvent::Button { button, down: true } => {
                h.local_buttons.insert(button);
                if button == Button::Left {
                    h.source.press();
                    self.share.send(ShareCmd::DragArm);
                }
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
                let msg = Msg::MouseButton { button, down };
                h.sent.record(&msg);
                send_tcp(h, msg);
                h.owed_left |= button == Button::Left && down;
                if !down && h.local_buttons.remove(&button) {
                    return false; // let the local UP through to avoid a stuck button
                }
            }
            RawEvent::Key { vk, down } => {
                let msg = Msg::Key { vk, down };
                h.sent.record(&msg);
                send_tcp(h, msg);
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

    fn take_back(&self, h: &mut HookState) {
        if self.mode.compare_exchange(CONTROLLED, LOCAL, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return;
        }
        h.source.end(); // what the other machine drags here ends with the button's release
        self.drag.step(Input::Leave);
        let (px, py) = self.cursor.lock().unwrap().at;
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

    /// The hook saw nothing of what was released during the switch: let go of everything.
    fn on_desktop_changed(&self) {
        self.drag.desktop_changed();
        let mode = {
            let mut h = self.hook.lock().unwrap();
            let mode = self.mode.load(Ordering::SeqCst);
            for msg in h.at_desktop_change(mode) {
                send_tcp(&h, msg);
            }
            if mode == FORWARDING {
                platform::lock_cursor(); // the new desktop has its own cursor position
            }
            mode
        };
        // Outside the hook lock: injecting can be slow.
        let mut held = self.held.lock().unwrap();
        let (keys, buttons) = held.at_desktop_change(mode == CONTROLLED);
        let keys = keys.into_iter().map(|vk| self.translate_key(vk));
        if buttons.contains(&Button::Left) {
            self.inj.keys(&escape_keys(keys, 0)); // files it drags must not be dropped
        } else {
            keys.for_each(|vk| self.inj.key(vk, false));
        }
        for b in buttons {
            self.inj.button(b, false);
        }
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
        if let RawEvent::Button { button: Button::Left, down } = *ev {
            if h.left_button(down, self.mode.load(Ordering::SeqCst)) {
                self.drag.let_go();
                return true;
            }
        }
        if self.drag.local_muted(ev) {
            return true;
        }
        // Paused: everything passes through and the edge does not cross.
        if h.link.is_none() || !self.sharing.load(Ordering::SeqCst) {
            return false;
        }

        if let RawEvent::Key { vk, down: true } = *ev {
            let paused = self.hotkey_paused_until.load(Ordering::SeqCst) > self.epoch.elapsed().as_millis() as u64;
            let key = if paused { None } else { self.settings.lock().unwrap().switch_hotkey };
            if key.is_some_and(|k| k.pressed(h.mods, vk, true)) {
                self.switch(&mut h);
                return true; // swallow the key
            }
        }

        match self.drag.own_input(ev, |from, dx, dy| self.desk.lock().unwrap().step(from, dx, dy)) {
            Some(true) => return true,
            Some(false) => {}
            None => match self.drag.local(ev, &mut h.local_buttons) {
                Local::Pass => {}
                Local::Swallow => return true,
                Local::TakeBack => {
                    self.take_back(&mut h);
                    return true;
                }
            },
        }

        match self.mode.load(Ordering::SeqCst) {
            FORWARDING => self.on_forwarding(&mut h, ev),
            CONTROLLED => {
                if !Self::wants_control_back(ev) {
                    return false;
                }
                self.take_back(&mut h);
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
        self.drag.entered();
        self.release_injected(true);
        let (x, y) = self.desk.lock().unwrap().place(self.edge(), ratio, self.inset());
        {
            let mut h = self.hook.lock().unwrap();
            if self.mode.load(Ordering::SeqCst) == FORWARDING {
                // Both cursors crossed at the same moment: the other side wins.
                platform::unlock_cursor();
            }
            let mut cursor = self.cursor.lock().unwrap();
            if let Some(hold) = cursor.hold {
                cursor.at = hold.spot; // a drop waits there for its files
            } else {
                cursor.at = (x, y);
                // Injected (and marked), so our own hook does not mistake it for local input.
                self.inj.move_to(x, y, 0, 0);
            }
            h.source.end(); // no crossing from here waits any more
            h.returned = false;
            self.mode.store(CONTROLLED, Ordering::SeqCst);
        }
        self.status(State::Controlled);
        info!("the other machine is controlling this one");
    }

    /// Injected cursor pushed out through our edge at `ratio`: hand control back, unless it is
    /// first to be known what is dragged. Whether control is gone.
    fn push_out(&self, ratio: f32) -> bool {
        let mut h = self.hook.lock().unwrap();
        if !self.controlled() {
            return true;
        }
        let Some(over) = self.ask_source(&mut h, ratio, false) else { return false };
        self.leave(h, over);
        true
    }

    /// Hands control back, and the files dragged here with it.
    fn leave(&self, mut h: MutexGuard<HookState>, over: Over) {
        if self.mode.compare_exchange(CONTROLLED, LOCAL, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return;
        }
        h.source.end();
        // Not held while injecting.
        drop(h);
        // Before anything is released: letting go of the button first would drop the files.
        self.drag.step(Input::Leave);
        self.release_injected(over.cancel);
        self.hand_over(&self.hook.lock().unwrap(), Msg::LeaveScreen { ratio: over.ratio }, over);
        self.status(self.idle_state());
        info!("control returned to the other machine");
    }

    /// The other machine used its failsafe or the switch hotkey, or was paused.
    fn released(&self) {
        let was_controlled = {
            // Both under the lock: a crossing that waits must not go on from `LOCAL`.
            let mut h = self.hook.lock().unwrap();
            let was = self.mode.compare_exchange(CONTROLLED, LOCAL, Ordering::SeqCst, Ordering::SeqCst).is_ok();
            if was {
                h.source.end();
            }
            was
        };
        if was_controlled {
            self.drag.step(Input::Leave);
            self.release_injected(true);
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
        if self.drag.peer_key(vk, down) {
            return;
        }
        if vk == VK_ESCAPE && down && self.hook.lock().unwrap().source.escape(Instant::now()) {
            self.share.send(ShareCmd::DragArm);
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
        // Windows ignores an injected Ctrl+Alt+Del: seen in what is about to be injected.
        let key = self.translate_key(vk);
        let held_now = held.keys.iter().map(|&k| self.translate_key(k)).collect();
        let secure = is_secure_attention(&held_now, key, down);
        held.key(vk, down);
        self.inj.key(key, down);
        if secure {
            self.raise_secure_attention();
        }
    }

    fn inject_button(&self, button: Button, down: bool) {
        if !self.controlled() || self.drag.peer_button(button, down) {
            return;
        }
        let mut h = self.hook.lock().unwrap();
        if !self.controlled() {
            return; // taken back meanwhile: nothing would let go of it
        }
        if button == Button::Left {
            if down {
                h.source.press();
                self.share.send(ShareCmd::DragArm);
            } else {
                h.source.end();
            }
        }
        // Taken before the hook lock goes: whoever ends the control from here on releases this too.
        let mut held = self.held.lock().unwrap();
        drop(h); // not held while injecting
        held.button(button, down);
        self.inj.button(button, down);
    }

    /// The button of a drag is not in `held`: only the drag lets go of it.
    fn inject_drag(&self, action: Action) {
        match action {
            Action::Press => self.inj.button(Button::Left, true),
            Action::Lift => self.inj.button(Button::Left, false),
            Action::Escape => self.inject_escape(),
            Action::Thaw => platform::thaw_cursor(),
            _ => {}
        }
    }

    /// Ends the OS drag on this machine. Neither on the hook thread nor under its lock.
    fn inject_escape(&self) {
        // Also those held on this machine's keyboard (macOS goes by the event's flags), as for the
        // switch hotkey. `HookState::mods` keeps them: the hook does not see what is injected.
        let mods = if cfg!(windows) { self.hook.lock().unwrap().mods } else { 0 };
        let mut held = self.held.lock().unwrap();
        let keys = escape_keys(held.keys.drain().map(|vk| self.translate_key(vk)), mods);
        // In one go: a held key repeats, and must not come between.
        self.inj.keys(&keys);
    }

    /// Releases every key/button we pressed on behalf of the other machine. `cancel`: the left
    /// button may be dragging files, which must not be dropped. Asking first would take time that
    /// a failsafe or a lost connection does not have, so the Esc goes to whatever it holds.
    fn release_injected(&self, cancel: bool) {
        // Its own statement: `inject_escape` takes the lock.
        let left = self.held.lock().unwrap().buttons.contains(&Button::Left);
        if cancel && left {
            self.inject_escape();
        }
        let mut held = self.held.lock().unwrap();
        self.release_keys(&mut held);
        for b in held.buttons.drain() {
            self.inj.button(b, false);
        }
    }

    fn release_keys(&self, held: &mut Held) {
        for vk in held.keys.drain() {
            self.inj.key(self.translate_key(vk), false);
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
        let held = self.cursor.lock().unwrap().hold.is_some();
        if (sx != 0 || sy != 0) && !held {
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
        let mut cursor = self.cursor.lock().unwrap();
        let desk = self.desk.lock().unwrap();
        let (nx, ny) = desk.step(cursor.at, dx, dy);
        let out = desk.at(edge, nx, ny) && pushes_out(edge, dx, dy) && self.edge_crossing();
        let (off, ratio) = (off_edge(&desk, edge, nx, ny), desk.ratio(edge, nx, ny));
        drop(desk);
        if out {
            drop(cursor); // the hook lock comes before it
            if self.push_out(ratio) {
                return;
            }
            cursor = self.cursor.lock().unwrap();
        }
        cursor.at = (nx, ny);
        let held = cursor.hold.is_some();
        drop(cursor);
        if held {
            return;
        }
        self.inj.move_to(nx, ny, dx, dy);
        if off {
            self.hook.lock().unwrap().source.left_edge();
        }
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

/// How far the cursor may stray from the edge while a crossing waits there.
const EDGE_SLACK: i32 = 10;

/// The cursor has left `edge`, by more than a hand shakes.
fn off_edge(desk: &Desktop, edge: Edge, x: i32, y: i32) -> bool {
    let (x, y) = match edge {
        Edge::Left => (x - EDGE_SLACK, y),
        Edge::Right => (x + EDGE_SLACK, y),
        Edge::Top => (x, y - EDGE_SLACK),
        Edge::Bottom => (x, y + EDGE_SLACK),
    };
    !desk.at(edge, x, y)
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

/// Why a `FilesOffer` is turned down right away: sharing is paused, or it is a copied file
/// list (`clip`) and clipboard sharing is off.
fn offer_refusal(sharing: bool, clipboard: bool, clip: bool) -> Option<&'static str> {
    (!sharing || (clip && !clipboard)).then_some("paused")
}

fn send_tcp(h: &HookState, msg: Msg) {
    if let Some(l) = &h.link {
        let _ = l.tcp.send(msg);
    }
}

/// `send_tcp` for what the sharing made for link `epoch`: by now it may be another one.
fn send_shared(h: &HookState, epoch: u64, msg: Msg) {
    if h.link.as_ref().is_some_and(|l| l.epoch == epoch) {
        send_tcp(h, msg);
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
    fn ctrl_alt_del_is_noticed_once_with_either_side_modifiers() {
        for ctrl in [0x11, 0xA2, 0xA3] {
            for alt in [0x12, 0xA4, 0xA5] {
                let held = HashSet::from([ctrl, alt]);
                assert!(is_secure_attention(&held, 0x2E, true), "{ctrl:#x} {alt:#x}");
            }
        }
        let both = HashSet::from([0xA2, 0xA4]);
        assert!(!is_secure_attention(&HashSet::from([0xA4]), 0x2E, true), "no Ctrl");
        assert!(!is_secure_attention(&HashSet::from([0xA2]), 0x2E, true), "no Alt");
        assert!(!is_secure_attention(&both, 0x2E, false), "release");
        assert!(!is_secure_attention(&both, 0x08, true), "Backspace");
        assert!(!is_secure_attention(&HashSet::from([0xA2, 0xA4, 0x2E]), 0x2E, true), "auto-repeat");
    }

    #[test]
    fn both_sides_of_a_held_modifier_are_let_go() {
        assert!(modifier_keys(0).is_empty());
        assert_eq!(modifier_keys(MOD_CTRL), [0xA2, 0xA3]);
        assert_eq!(modifier_keys(MOD_ALT | MOD_SHIFT), [0xA4, 0xA5, 0xA0, 0xA1]);
    }

    #[test]
    fn desktop_change_releases_what_was_forwarded() {
        let mut s = Sent::default();
        s.keys.insert(0x12);
        s.buttons.insert(Button::Left);
        let msgs = release_sent(&mut s);
        assert!(msgs.contains(&Msg::Key { vk: 0x12, down: false }));
        assert!(msgs.contains(&Msg::MouseButton { button: Button::Left, down: false }));
        assert!(s.keys.is_empty() && s.buttons.is_empty());
        assert!(release_sent(&mut s).is_empty());
    }

    #[test]
    fn what_may_be_dragged_over_there_is_cancelled_before_the_button_is_let_go() {
        let mut s = Sent::default();
        s.keys.insert(0xA2);
        s.buttons.insert(Button::Left);
        let key = |vk, down| Msg::Key { vk, down };
        let up = Msg::MouseButton { button: Button::Left, down: false };
        // Ctrl first: with it Esc is something else.
        assert_eq!(release_sent(&mut s), [key(0xA2, false), key(VK_ESCAPE, true), key(VK_ESCAPE, false), up]);
        s.buttons.insert(Button::Right);
        assert_eq!(release_sent(&mut s), [Msg::MouseButton { button: Button::Right, down: false }]);
    }

    #[test]
    fn the_release_of_a_swallowed_press_is_swallowed_once_control_is_back() {
        let mut h = HookState::default();
        assert!(!h.left_button(false, LOCAL), "its press went through");
        h.owed_left = true;
        assert!(!h.left_button(false, FORWARDING), "the other machine gets it");
        assert!(!h.owed_left);
        h.owed_left = true;
        assert!(h.left_button(false, LOCAL));
        assert!(!h.left_button(false, LOCAL));
        h.owed_left = true; // that release was missed
        assert!(!h.left_button(true, LOCAL));
        assert!(!h.left_button(false, LOCAL));
    }

    #[test]
    fn files_are_pulled_only_right_after_control_came_back() {
        let mut h = HookState { returned: true, owed_left: true, ..Default::default() };
        assert_eq!(h.pulled(LOCAL), Some(false));
        assert_eq!(h.pulled(LOCAL), None, "once");
        let mut h = HookState { returned: true, owed_left: true, ..Default::default() };
        h.left_button(false, LOCAL);
        assert_eq!(h.pulled(LOCAL), Some(true), "let go on the way");
        let mut h = HookState { returned: true, ..Default::default() };
        h.left_button(true, LOCAL);
        assert_eq!(h.pulled(LOCAL), None, "the button is pressed for something else");
        for mode in [FORWARDING, CONTROLLED] {
            assert_eq!(HookState { returned: true, ..Default::default() }.pulled(mode), None);
        }
    }

    #[test]
    fn only_what_is_still_held_over_there_is_remembered() {
        let mut s = Sent::default();
        s.record(&Msg::Key { vk: 0x41, down: true });
        s.record(&Msg::Key { vk: 0x41, down: true }); // auto-repeat
        s.record(&Msg::MouseButton { button: Button::Right, down: true });
        s.record(&Msg::MouseButton { button: Button::Right, down: false });
        assert_eq!(release_sent(&mut s), [Msg::Key { vk: 0x41, down: false }]);
    }

    #[test]
    fn a_desktop_change_releases_over_there_only_while_forwarding() {
        for mode in [LOCAL, FORWARDING, CONTROLLED] {
            let mut h = HookState { mods: 7, owed_left: true, returned: true, ..Default::default() };
            h.sent.record(&Msg::Key { vk: 0x41, down: true });
            h.local_keys.insert(0x10);
            h.local_buttons.insert(Button::Left);
            let msgs = h.at_desktop_change(mode);
            let expected: &[Msg] = if mode == FORWARDING { &[Msg::Key { vk: 0x41, down: false }] } else { &[] };
            assert_eq!(msgs, expected, "mode {mode}");
            assert_eq!(h.mods, 0);
            assert!(!h.owed_left && !h.returned, "the release may have been missed");
            // Their DOWN went through locally, so their UP still has to.
            assert!(h.local_keys.contains(&0x10) && h.local_buttons.contains(&Button::Left), "mode {mode}");
        }
    }

    #[test]
    fn what_a_desktop_change_released_is_released_once_more_at_the_next() {
        let mut held = Held::default();
        held.key(0x12, true);
        held.button(Button::Left, true);
        let first = (vec![0x12], vec![Button::Left]);
        assert_eq!(held.at_desktop_change(true), first);
        assert!(held.keys.is_empty() && held.buttons.is_empty());
        // The old desktop may not have seen those, even if control has moved on since.
        assert_eq!(held.at_desktop_change(false), first);
        assert_eq!(held.at_desktop_change(false), (vec![], vec![]), "only once more");
    }

    #[test]
    fn what_was_pressed_again_is_not_released_again() {
        let mut held = Held::default();
        held.key(0x12, true);
        held.key(0x41, true);
        held.button(Button::Left, true);
        held.at_desktop_change(true);
        held.key(0x12, true);
        held.button(Button::Left, true);
        assert_eq!(held.at_desktop_change(false), (vec![0x41], vec![]));
        assert!(held.keys.contains(&0x12) && held.buttons.contains(&Button::Left), "still held for the other side");
    }

    #[test]
    fn what_the_sharing_made_for_an_old_link_is_not_sent_on_a_new_one() {
        let (tcp, sent) = mpsc::channel();
        let (motion, _motion) = mpsc::channel();
        let h = HookState { link: Some(Link { tcp, motion, epoch: 2 }), ..Default::default() };
        send_shared(&h, 1, Msg::BlobCancel { id: 1 });
        send_shared(&h, 2, Msg::BlobCancel { id: 2 });
        assert_eq!(sent.try_iter().collect::<Vec<_>>(), [Msg::BlobCancel { id: 2 }]);
    }

    #[test]
    fn the_drag_goes_out_before_the_clipboard() {
        let items = vec![DragItem { name: "a.txt".into(), dir: false }];
        for first in [Msg::EnterScreen { ratio: 0.5 }, Msg::LeaveScreen { ratio: 0.5 }] {
            assert_eq!(start_messages(first.clone(), None), vec![first.clone()]);
            let with = start_messages(first.clone(), Some(items.clone()));
            assert_eq!(with, [first, Msg::DragStart { items: items.clone() }]);
        }
    }

    #[test]
    fn the_sharing_sends_the_dragged_files_before_the_clipboard() {
        let paths = vec!["/a.txt".to_string()];
        assert_eq!(start_commands(None, false), [ShareCmd::Push]);
        let send = ShareCmd::DragSend { paths: paths.clone(), paused: true };
        assert_eq!(start_commands(Some(paths), true), [send, ShareCmd::Push]);
    }

    #[test]
    fn a_shaking_hand_does_not_leave_the_edge() {
        let desk = Desktop::new(vec![Rect { x: 0, y: 0, w: 1920, h: 1080 }]);
        assert!(!off_edge(&desk, Edge::Right, 1919, 5) && !off_edge(&desk, Edge::Right, 1919 - EDGE_SLACK, 5));
        assert!(off_edge(&desk, Edge::Right, 1918 - EDGE_SLACK, 5));
        assert!(!off_edge(&desk, Edge::Left, EDGE_SLACK, 5) && off_edge(&desk, Edge::Left, EDGE_SLACK + 1, 5));
        assert!(!off_edge(&desk, Edge::Top, 5, EDGE_SLACK) && off_edge(&desk, Edge::Top, 5, EDGE_SLACK + 1));
        assert!(off_edge(&desk, Edge::Bottom, 5, 1078 - EDGE_SLACK));
    }

    #[test]
    fn escape_comes_after_every_key_is_let_go() {
        assert_eq!(escape_keys([], 0), [(VK_ESCAPE, true), (VK_ESCAPE, false)]);
        let keys = [(0x41, false), (0xA2, false), (0xA3, false), (VK_ESCAPE, true), (VK_ESCAPE, false)];
        assert_eq!(escape_keys([0x41], MOD_CTRL), keys);
    }

    #[test]
    fn a_desktop_change_ends_a_drag_that_went_over() {
        for (mode, files, expected) in
            [(FORWARDING, true, vec![Msg::DragCancel]), (FORWARDING, false, vec![]), (LOCAL, true, vec![])]
        {
            let mut h = HookState::default();
            h.source.press();
            h.source.crossed(files);
            assert_eq!(h.at_desktop_change(mode), expected, "mode {mode}, files {files}");
            assert_eq!(h.at_desktop_change(mode), [], "only once");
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

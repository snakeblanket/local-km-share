//! Peer engine: both machines share their keyboard and mouse with each other, like
//! Mouse Without Borders. Either machine's mouse can cross to the other screen.
//!
//! Each machine is always in one of three modes:
//!
//! * `LOCAL`       its own input stays here.
//! * `FORWARDING`  its cursor crossed `edge`: its input goes to the other machine and is
//!                 swallowed here (cursor locked).
//! * `CONTROLLED`  the other machine's input is injected here.
//!
//! ```text
//! LOCAL      --(own cursor reaches `edge`)-----------> FORWARDING  (EnterScreen sent)
//! FORWARDING --(LeaveScreen received)----------------> LOCAL       (cursor put back on `edge`)
//! FORWARDING --(failsafe Ctrl+Alt+Shift+Q)-----------> LOCAL       (ReleaseAll sent)
//! LOCAL      --(EnterScreen received)----------------> CONTROLLED
//! CONTROLLED --(injected cursor pushed out of `edge`)-> LOCAL      (LeaveScreen sent)
//! CONTROLLED --(own physical input)------------------> LOCAL       (LeaveScreen sent: take back)
//! CONTROLLED --(ReleaseAll received)-----------------> LOCAL
//! any        --(connection lost)---------------------> LOCAL
//! ```
//!
//! The connection itself is asymmetric only in who dials: `role = master` listens
//! (TCP+UDP on `bind`), `role = client` connects to `peer`. After the handshake both
//! sides run the same code.
//!
//! Our own injected events never reach `on_event` (Windows flags them as injected, the
//! macOS backend marks them), so only real local input can take control back.

use crate::clipboard::ClipSync;
use crate::config::Settings;
use crate::input::{is_failsafe, update_mods, Button, Desktop, Edge, HookHandler, RawEvent};
use crate::keymap::{remap_mac_to_win, remap_win_to_mac, win_ime_key_to_mac};
use crate::net::{writer_loop, PEER_TIMEOUT};
use crate::platform::{self, Injector};
use crate::protocol::{
    decode_motion, encode_motion_into, read_msg, read_msg_buf, seq_newer, write_msg, MotionPacket, Msg, Os, KEEPALIVE, VERSION,
};
use crate::ipc::{self, Event, State};
use crate::status;
use anyhow::{bail, Context, Result};
use log::{info, warn};
use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::process;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const LOCAL: u8 = 0;
const FORWARDING: u8 = 1;
const CONTROLLED: u8 = 2;

/// Physical mouse movement (|dx|+|dy| in one event) that takes control back while this
/// machine is being controlled. Ignores sub-pixel jitter from a bumped desk.
const TAKEBACK_MOVE: i32 = 3;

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

pub struct Peer {
    cfg: Settings,
    /// Edge of this screen the other machine is on.
    edge: Edge,
    /// Local address (TCP+UDP when listening, UDP only when dialing).
    bind: SocketAddr,
    /// Address to dial; `None` = listen.
    dial: Option<SocketAddr>,
    /// This machine's displays; refreshed at every connection.
    desk: Mutex<Desktop>,
    inj: Injector,
    mode: AtomicU8,
    hook: Mutex<HookState>,
    held: Mutex<Held>,
    /// Virtual cursor position while controlled; avoids querying the OS for every packet.
    pos: Mutex<(i32, i32)>,
    session: AtomicU32,
    peer_ip: Mutex<Option<IpAddr>>,
    /// The other machine's OS (`os_code`); modifier keys are remapped only if it differs
    /// from ours. Read on every injected key, so an atomic rather than a lock.
    peer_os: AtomicU8,
    /// Last accepted UDP `seq`, tagged with `SEQ_VALID`; 0 = none yet this session.
    last_seq: AtomicU64,
    /// When the last UDP datagram from the other machine arrived, in ms since `epoch`.
    udp_seen: AtomicU64,
    epoch: Instant,
    /// The other machine cannot receive our UDP: send motion over TCP.
    motion_over_tcp: Arc<AtomicBool>,
    clip: ClipSync,
    jobs: Sender<Job>,
}

pub fn run(cfg: Settings) -> Result<()> {
    // Temporary until pairing/connection manager (task 7): dial the last known address, else listen.
    let dial = cfg.peer.as_ref().and_then(|p| p.last_addr);
    let edge = cfg.peer.as_ref().map(|p| p.edge).unwrap_or(Edge::Right);
    let bind: SocketAddr = if dial.is_some() { "0.0.0.0:24801" } else { "0.0.0.0:24800" }.parse().expect("valid address");
    let udp = Arc::new(UdpSocket::bind(bind).with_context(|| format!("binding UDP {}", bind))?);
    let desk = Desktop::new(platform::screens());
    info!(
        "displays {:?}, the other machine is on the {:?} edge (set it to {:?} there)",
        desk.screens,
        edge,
        edge.opposite()
    );

    let (jobs, job_rx) = mpsc::channel();
    let peer = Arc::new(Peer {
        inj: Injector::new(),
        clip: ClipSync::new(cfg.clipboard),
        cfg,
        edge,
        bind,
        dial,
        desk: Mutex::new(desk),
        mode: AtomicU8::new(LOCAL),
        hook: Mutex::new(HookState::default()),
        held: Mutex::new(Held::default()),
        pos: Mutex::new((0, 0)),
        session: AtomicU32::new(0),
        peer_ip: Mutex::new(None),
        peer_os: AtomicU8::new(os_code(Os::current())),
        last_seq: AtomicU64::new(0),
        udp_seen: AtomicU64::new(0),
        epoch: Instant::now(),
        motion_over_tcp: Arc::new(AtomicBool::new(false)),
        jobs,
    });

    let p = peer.clone();
    status::on_exit(move || p.disconnect());
    ipc::emit(&Event::Status { state: State::Searching });

    let p = peer.clone();
    thread::Builder::new().name("peer-jobs".into()).spawn(move || {
        for job in job_rx {
            match job {
                Job::ReleaseInjected => p.release_injected(),
            }
        }
    })?;

    let (p, u) = (peer.clone(), udp.clone());
    thread::Builder::new().name("peer-udp".into()).spawn(move || p.udp_loop(&u))?;

    let p = peer.clone();
    thread::Builder::new().name("peer-net".into()).spawn(move || p.network(udp))?;

    // Blocks: the hook (and its event loop) must live on this thread.
    platform::run_hook(peer)
}

// ---------------------------------------------------------------- connection

impl Peer {
    fn network(self: &Arc<Self>, udp: Arc<UdpSocket>) {
        match self.dial {
            None => {
                if let Err(e) = self.listen(&udp) {
                    log::error!("network failed: {e:#}");
                    process::exit(1);
                }
            }
            Some(addr) => loop {
                let r = TcpStream::connect_timeout(&addr, Duration::from_secs(3))
                    .with_context(|| format!("connecting to {addr}"))
                    .and_then(|s| self.session(s, &udp, true));
                if let Err(e) = r {
                    warn!("disconnected: {e:#}");
                }
                self.disconnect();
                thread::sleep(Duration::from_secs(2));
            },
        }
    }

    fn listen(self: &Arc<Self>, udp: &Arc<UdpSocket>) -> Result<()> {
        let listener = TcpListener::bind(self.bind).with_context(|| format!("binding TCP {}", self.bind))?;
        info!("listening on {} (TCP+UDP), waiting for the other machine", self.bind);
        for stream in listener.incoming() {
            let stream = match stream {
                Ok(s) => s,
                Err(e) => {
                    warn!("accept failed: {e}");
                    continue;
                }
            };
            if let Err(e) = self.session(stream, udp, false) {
                warn!("session ended: {e:#}");
            }
            self.disconnect();
        }
        Ok(())
    }

    fn session(self: &Arc<Self>, stream: TcpStream, udp: &Arc<UdpSocket>, dialed: bool) -> Result<()> {
        let peer = stream.peer_addr()?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(PEER_TIMEOUT))?;
        let mut rd = stream.try_clone()?;
        let my_port = udp.local_addr()?.port();
        let hello = |session| Msg::Hello { version: VERSION, session, udp_port: my_port, os: Os::current() };

        // The listener picks the session id; the dialer echoes it.
        let (session, peer_udp, peer_os) = if dialed {
            match read_msg(&mut rd)? {
                Msg::Hello { version, session, udp_port, os } if version == VERSION => {
                    write_msg(&mut rd, &hello(session))?;
                    (session, udp_port, os)
                }
                Msg::Hello { version, .. } => bail!("{peer} speaks protocol v{version}, this build v{VERSION}; update both"),
                other => bail!("bad handshake from {peer}: {other:?}"),
            }
        } else {
            let session = new_session_id();
            write_msg(&mut rd, &hello(session))?;
            match read_msg(&mut rd)? {
                Msg::Hello { version, session: s, udp_port, os } if version == VERSION && s == session => {
                    (session, udp_port, os)
                }
                Msg::Hello { version, .. } if version != VERSION => {
                    bail!("{peer} speaks protocol v{version}, this build v{VERSION}; update both")
                }
                other => bail!("bad handshake from {peer}: {other:?}"),
            }
        };

        self.peer_os.store(os_code(peer_os), Ordering::SeqCst);
        self.last_seq.store(0, Ordering::SeqCst);
        self.mark_udp_seen();
        self.motion_over_tcp.store(false, Ordering::SeqCst);
        *self.peer_ip.lock().unwrap() = Some(peer.ip());
        self.session.store(session, Ordering::SeqCst);
        self.clip.reset();
        {
            // Displays may have been plugged in or rearranged since the last connection.
            let desk = Desktop::new(platform::screens());
            let mut cur = self.desk.lock().unwrap();
            if cur.screens != desk.screens {
                info!("displays changed: {:?}", desk.screens);
                *cur = desk;
            }
        }

        let (tx, rx) = mpsc::channel();
        let wr = stream.try_clone()?;
        thread::Builder::new().name("peer-writer".into()).spawn(move || writer_loop(wr, rx))?;
        let (mtx, mrx) = mpsc::channel();
        let sender = MotionSender {
            udp: udp.clone(),
            dest: SocketAddr::new(peer.ip(), peer_udp),
            session,
            tcp: tx.clone(),
            over_tcp: self.motion_over_tcp.clone(),
        };
        thread::Builder::new().name("peer-motion".into()).spawn(move || sender.run(mrx))?;
        let (me, tcp) = (self.clone(), tx.clone());
        thread::Builder::new().name("peer-udp-watch".into()).spawn(move || me.watch_udp(session, tcp))?;

        self.hook.lock().unwrap().link = Some(Link { tcp: tx, motion: mtx });
        ipc::emit(&Event::Status { state: State::Connected });
        info!("connected to {peer} ({peer_os:?}); move the cursor to the {:?} edge to cross over", self.edge);

        let mut buf = Vec::with_capacity(256);
        loop {
            match read_msg_buf(&mut rd, &mut buf)? {
                Msg::EnterScreen { ratio } => self.enter(ratio),
                Msg::LeaveScreen { ratio } => self.return_local(ratio),
                Msg::ReleaseAll => self.released(),
                Msg::Key { vk, down } => self.inject_key(vk, down),
                Msg::MouseButton { button, down } => self.inject_button(button, down),
                Msg::Clipboard { text } => self.clip.apply(text),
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
                Msg::Heartbeat | Msg::Hello { .. } => {}
                // Pairing messages belong to a pairing exchange, never an established session.
                Msg::PairRequest | Msg::PairRejected | Msg::PairSpake { .. } | Msg::PairSealed { .. } | Msg::PairFailed => {}
            }
        }
    }

    /// Watches UDP from the other machine for one session. The other side sends a
    /// keepalive every second, so silence means a firewall drops its UDP: tell it to send
    /// mouse movement over TCP until UDP comes through again.
    fn watch_udp(&self, session: u32, tcp: Sender<Msg>) {
        let mut blocked = false;
        loop {
            thread::sleep(Duration::from_millis(500));
            if self.session.load(Ordering::SeqCst) != session || self.hook.lock().unwrap().link.is_none() {
                return; // session over; dropping `tcp` lets its writer finish
            }
            let silent = self.now_ms().saturating_sub(self.udp_seen.load(Ordering::Relaxed)) > UDP_SILENCE.as_millis() as u64;
            if silent == blocked {
                continue;
            }
            blocked = silent;
            if tcp.send(Msg::UdpStatus { ok: !blocked }).is_err() {
                return;
            }
            if blocked {
                let port = self.bind.port();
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
    fn disconnect(&self) {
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
        ipc::emit(&Event::Status { state: State::Searching });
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
        let (x, y) = self.desk.lock().unwrap().place(self.edge, ratio, self.cfg.edge_inset);
        platform::unlock_cursor();
        platform::set_cursor_pos(x, y);
        ipc::emit(&Event::Status { state: State::Connected });
        info!("control is back on this machine");
    }

    /// Failsafe: stop forwarding immediately and tell the other machine to release everything.
    fn force_local(&self, h: &HookState) {
        if self.mode.compare_exchange(FORWARDING, LOCAL, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            platform::unlock_cursor();
            send_tcp(h, Msg::ReleaseAll);
            ipc::emit(&Event::Status { state: State::Connected });
            warn!("failsafe (Ctrl+Alt+Shift+Q): local control restored");
        }
    }

    /// LOCAL mode: watch for the cursor reaching the edge; otherwise let input through.
    fn on_local(&self, h: &mut HookState, ev: &RawEvent) -> bool {
        match *ev {
            RawEvent::Move { x, y, .. } => {
                let desk = self.desk.lock().unwrap();
                if desk.at(self.edge, x, y) {
                    let ratio = desk.ratio(self.edge, x, y);
                    drop(desk);
                    send_tcp(h, Msg::EnterScreen { ratio });
                    if let Some(l) = &h.link {
                        self.clip.push(&l.tcp); // read off the hook thread, sent after EnterScreen
                    }
                    self.mode.store(FORWARDING, Ordering::SeqCst);
                    platform::lock_cursor();
                    ipc::emit(&Event::Status { state: State::Forwarding });
                    info!("controlling the other machine");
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
        let ratio = self.desk.lock().unwrap().ratio(self.edge, px, py);
        send_tcp(h, Msg::LeaveScreen { ratio });
        let _ = self.jobs.send(Job::ReleaseInjected);
        ipc::emit(&Event::Status { state: State::Connected });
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
        if h.link.is_none() {
            return false;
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
        self.release_injected();
        let (x, y) = self.desk.lock().unwrap().place(self.edge, ratio, self.cfg.edge_inset);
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
        ipc::emit(&Event::Status { state: State::Controlled });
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
        ipc::emit(&Event::Status { state: State::Connected });
        info!("control returned to the other machine");
    }

    /// The other machine used its failsafe.
    fn released(&self) {
        if self.mode.compare_exchange(CONTROLLED, LOCAL, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            self.release_injected();
            ipc::emit(&Event::Status { state: State::Connected });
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
        match (self.peer_os(), Os::current()) {
            (Os::Windows, Os::MacOS) => remap_win_to_mac(vk, &self.cfg.keymap),
            (Os::MacOS, Os::Windows) => remap_mac_to_win(vk, &self.cfg.keymap),
            _ => vk,
        }
    }

    /// Korean IME keys from a Windows keyboard have no Mac key; they become a key sequence.
    fn ime_sequence(&self, vk: u16) -> Option<&'static [(u16, bool)]> {
        match (self.peer_os(), Os::current()) {
            (Os::Windows, Os::MacOS) => win_ime_key_to_mac(vk, &self.cfg.keymap),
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
            if *self.peer_ip.lock().unwrap() != Some(src.ip()) {
                continue;
            }
            self.mark_udp_seen();
            let Some(p) = decode_motion(&buf[..n]) else { continue }; // keepalive
            if p.session != self.session.load(Ordering::SeqCst) {
                continue;
            }
            // Only this thread advances `last_seq`; `session()` resets it to 0 between sessions.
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
            let sx = if self.cfg.invert_scroll_x { -sx } else { sx };
            let sy = if self.cfg.invert_scroll_y { -sy } else { sy };
            self.inj.scroll(sx, sy);
        }
        if dx == 0 && dy == 0 {
            return;
        }
        let edge = self.edge;
        let mut pos = self.pos.lock().unwrap();
        let desk = self.desk.lock().unwrap();
        let (nx, ny) = desk.step(*pos, dx, dy);
        if desk.at(edge, nx, ny) && pushes_out(edge, dx, dy) {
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

/// Sends our mouse movement to the other machine: over UDP normally, over TCP while the
/// other machine reports that our UDP does not reach it. Also sends the UDP keepalive.
struct MotionSender {
    udp: Arc<UdpSocket>,
    dest: SocketAddr,
    session: u32,
    tcp: Sender<Msg>,
    over_tcp: Arc<AtomicBool>,
}

impl MotionSender {
    /// Blocks for the first queued motion, merges everything already queued, sends ONE
    /// packet. Latency-neutral (no timer), but caps the packet rate when the mouse polls at
    /// 1-8 kHz. Ends when the session's link is dropped.
    fn run(self, rx: Receiver<[i32; 4]>) {
        platform::boost_thread_priority();
        let mut seq = 0u32;
        let mut buf = [0u8; 48];
        let _ = self.udp.send_to(KEEPALIVE, self.dest);
        loop {
            let mut acc = match rx.recv_timeout(KEEPALIVE_INTERVAL) {
                Ok(m) => m,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let _ = self.udp.send_to(KEEPALIVE, self.dest);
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
            seq = seq.wrapping_add(1);
            let pkt = MotionPacket { session: self.session, seq, dx: acc[0], dy: acc[1], scroll_x: acc[2], scroll_y: acc[3] };
            if let Some(n) = encode_motion_into(&pkt, &mut buf) {
                let _ = self.udp.send_to(&buf[..n], self.dest);
            }
        }
    }
}

fn new_session_id() -> u32 {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos() ^ d.as_secs() as u32).unwrap_or(1);
    t ^ process::id().rotate_left(16)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn leaves_only_when_pushing_out() {
        assert!(pushes_out(Edge::Left, -1, 0));
        assert!(!pushes_out(Edge::Left, 1, 0));
        assert!(pushes_out(Edge::Bottom, 0, 2));
        assert!(!pushes_out(Edge::Top, 5, 0));
    }
}

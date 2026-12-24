//! Roleless connection manager.
//!
//! Both machines listen on the same TCP+UDP port. With a stored peer, the device with the
//! lexicographically smaller `device_id` dials it (its mDNS address or `last_addr`) every
//! `DIAL_INTERVAL`; the other only accepts. A connection always starts with a plaintext
//! `Hello` from both sides; the listener then answers the dialer's intent:
//!
//! * `Intent::Pair` -> `PairRejected` (not in pairing mode; no IPC event), or `Accepted`,
//!   then up to three SPAKE2 attempts with the code the listener shows (`pairing`), then
//!   Noise KK on the same connection.
//! * `Intent::Resume` -> `PairRejected` (not the stored peer), or `Accepted` and Noise KK
//!   with the stored key (`secure`).
//!
//! Every message after that goes through the encrypted channel and UDP motion is sealed with
//! keys from the same handshake: there is no plaintext session. A session counts as
//! connected only after the first message that decrypts, so a replayed handshake message
//! never produces `Connected`. One session is live at a time; a newer authenticated session
//! replaces the old one.
//!
//! Threads: `run` is the control loop (commands, discovery, dialing); one accept thread; one
//! thread per connection (hello, pairing, handshake, then the session's reader); one writer
//! thread per session (`net::writer_loop_with`). The engine (`EngineLink`) gets the session's
//! senders and keys and owns input, injection and UDP.

use crate::config::{PeerRecord, Prefs, Settings};
use crate::discovery::{clamp_name, Discovery, Seen};
use crate::identity::Identity;
use crate::input::Edge;
use crate::ipc::{Command, Event, PeerSummary, State};
use crate::net::{writer_loop_with, PEER_TIMEOUT};
use crate::pairing::{self, Introduce, PairError};
use crate::protocol::{decode_msg, read_msg, write_msg, Intent, Msg, Os, VERSION};
use crate::secure::{self, HandshakeError, SecureReader, UdpKeys};
use anyhow::{anyhow, bail, Context, Result};
use log::{debug, info, warn};
use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Per read/write while exchanging Hello, pairing messages and the Noise handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a pairing waits for a person to type the code (no read timeout meanwhile).
const CODE_WAIT: Duration = Duration::from_secs(120);
/// How often the dialer checks for a hang-up while waiting for the code.
const CODE_POLL: Duration = Duration::from_millis(250);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// Reconnect attempts to the stored peer, at most one per interval.
const DIAL_INTERVAL: Duration = Duration::from_secs(2);
const MAX_PAIR_ATTEMPTS: usize = 3;
/// Wrong codes allowed in one pairing-mode session (all requests together) before pairing
/// mode turns itself off.
const MAX_PAIR_FAILURES: usize = 10;
/// The responder waits this long after each wrong code before going on (slows guessing).
const WRONG_CODE_DELAY: Duration = Duration::from_secs(1);
const MAX_HELLO: usize = 1024;
/// After sending `Unpair`, how long the session may stay open for it to be delivered.
const UNPAIR_LINGER: Duration = Duration::from_millis(500);

/// Ends a session from the engine's side (shuts the TCP stream down).
pub type Closer = Arc<dyn Fn() + Send + Sync>;

/// One authenticated session, handed to the engine.
pub struct SessionInfo {
    /// Messages for the peer (encrypted by the session's writer).
    pub tcp: Sender<Msg>,
    pub udp: Arc<UdpSocket>,
    pub udp_dest: SocketAddr,
    /// UDP session id (from the handshake hash; both sides agree).
    pub session: u32,
    pub keys: UdpKeys,
    pub peer_os: Os,
    /// Edge of this screen the peer is on.
    pub edge: Edge,
    /// Who keeps control when both cursors cross at the same moment: the smaller `device_id`
    /// (the same side that dials the connection).
    pub wins_ties: bool,
    /// Call to end the session (e.g. UDP sequence numbers used up); conn then re-handshakes.
    pub close: Closer,
}

/// What `conn` needs from the input engine (`peer::PeerLink`; a fake in tests).
pub trait EngineLink: Send + Sync {
    fn on_connected(&self, s: SessionInfo);
    fn on_msg(&self, m: Msg);
    fn on_disconnected(&self);
    /// The layout edge changed (locally or from the peer).
    fn set_edge(&self, _edge: Edge) {}
    /// `SetSharing`: paused means the hook passes everything through and edges do not cross.
    fn set_sharing(&self, _on: bool) {}
    /// The clipboard-sharing preference changed (`UpdatePrefs`).
    fn set_clipboard(&self, _on: bool) {}
    /// `SendFiles`: send the files at `paths` (or the folder at the first path) to the peer.
    fn send_files(&self, _paths: Vec<String>, _folder: bool) {}
    /// `CancelFiles`: cancel the batches of files in progress.
    fn cancel_files(&self) {}
    /// `SecureAttention`: raise the Ctrl+Alt+Del screen on the peer.
    fn secure_attention(&self) {}
    /// `RecordingHotkey`: the settings window is capturing a new switch hotkey.
    fn set_hotkey_recording(&self, _on: bool) {}
}

/// Environment of a connection manager; production uses the config file, mDNS and 0.0.0.0.
pub struct Env {
    /// Where settings changes (peer record, layout) are saved; `None` keeps them in memory.
    pub config_path: Option<PathBuf>,
    pub discovery: bool,
    pub bind_ip: IpAddr,
}

/// A peer's `Hello`, already validated. Unauthenticated: only a hint until pairing or
/// the handshake proves who sent it.
#[derive(Debug)]
pub struct PeerHello {
    pub device_id: String,
    pub name: String,
    pub os: Os,
    pub udp_port: u16,
    pub intent: Intent,
}

#[derive(Debug)]
pub enum HelloError {
    Version(u8),
    Io(io::Error),
    Bad(String),
}

impl fmt::Display for HelloError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HelloError::Version(v) if *v < VERSION => {
                write!(f, "peer runs an older version (protocol v{v}, this build v{VERSION}); update it")
            }
            HelloError::Version(v) => {
                write!(f, "peer runs a newer version (protocol v{v}, this build v{VERSION}); update this one")
            }
            HelloError::Io(e) => write!(f, "{e}"),
            HelloError::Bad(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for HelloError {}

/// A device id is the hex of the first 8 bytes of its public key.
fn id_matches_key(id: &str, key: &[u8; 32]) -> bool {
    id == hex::encode(&key[..8])
}

fn valid_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Reads the peer's `Hello`. The version byte is checked before anything else is decoded,
/// so an older (or newer) peer fails with a clear message instead of a decode error.
pub fn read_hello<R: Read>(r: &mut R) -> Result<PeerHello, HelloError> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).map_err(HelloError::Io)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_HELLO {
        return Err(HelloError::Bad(format!("oversized Hello ({len} bytes)")));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).map_err(HelloError::Io)?;
    // postcard: variant index 0 (`Hello`) is one byte, then `version: u8` as is.
    if body.len() >= 2 && body[0] == 0 && body[1] != VERSION {
        return Err(HelloError::Version(body[1]));
    }
    match decode_msg(&body) {
        Ok(Msg::Hello { device_id, name, os, udp_port, intent, .. }) if valid_id(&device_id) => {
            Ok(PeerHello { device_id, name: clamp_name(&name), os, udp_port, intent })
        }
        Ok(Msg::Hello { .. }) => Err(HelloError::Bad("Hello with an invalid device id".into())),
        Ok(_) => Err(HelloError::Bad("expected Hello".into())),
        Err(e) => Err(HelloError::Bad(format!("malformed Hello: {e}"))),
    }
}

fn handshake_timeouts(s: &TcpStream) -> io::Result<()> {
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    s.set_write_timeout(Some(HANDSHAKE_TIMEOUT))
}

/// "ip:port" or a bare IP (then `port`).
fn parse_addr(s: &str, port: u16) -> Option<SocketAddr> {
    let s = s.trim();
    s.parse::<SocketAddr>().ok().or_else(|| s.parse::<IpAddr>().ok().map(|ip| SocketAddr::new(ip, port)))
}

struct Live {
    gen: u64,
    tcp: Sender<Msg>,
    stream: TcpStream,
}

enum Input {
    Cmd(Command),
    Seen(Seen),
}

struct Core {
    id: Identity,
    engine: Arc<dyn EngineLink>,
    settings: Arc<Mutex<Settings>>,
    events: Sender<Event>,
    env: Env,
    port: u16,
    udp: Arc<UdpSocket>,
    pairing_mode: AtomicBool,
    sharing: AtomicBool,
    /// An inbound pairing is in progress (one at a time).
    responding: AtomicBool,
    /// Wrong codes in the current pairing-mode session.
    pair_failures: AtomicUsize,
    /// The inbound pairing's stream, so `PairingMode{on:false}` can cancel it.
    responder_stream: Mutex<Option<TcpStream>>,
    live: Mutex<Option<Live>>,
    /// Connections being set up (hello/pairing/handshake); no auto-dial meanwhile.
    pending: AtomicUsize,
    /// Needs-repair flag (TrustBroken rules 2/3); stops auto-dial. In memory only: cleared by
    /// Pair, Unpair or an engine restart, never by retrying.
    trust_broken: Mutex<Option<String>>,
    /// Codes typed for the outbound pairing in progress, tagged with its number.
    codes: Mutex<Option<(u64, Sender<String>)>>,
    next_gen: AtomicU64,
    /// Latest mDNS address per device id (untrusted hint).
    seen: Mutex<HashMap<String, SocketAddr>>,
    save_lock: Mutex<()>,
    /// LAN advertisement, kept so a new device name can be announced.
    discovery: Mutex<Option<Discovery>>,
}

/// Counts a connection in setup for as long as it lives (or until the session is live).
struct Pending(Arc<Core>);

impl Pending {
    fn new(core: &Arc<Core>) -> Pending {
        core.pending.fetch_add(1, Ordering::SeqCst);
        Pending(core.clone())
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.0.pending.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Runs the connection manager; returns only if the port cannot be bound.
/// `port` is both the TCP listening port and the UDP port; `events` receives every IPC event.
pub fn run(
    engine: Arc<dyn EngineLink>,
    id: Identity,
    settings: Arc<Mutex<Settings>>,
    cmds: Receiver<Command>,
    port: u16,
    events: Sender<Event>,
    env: Env,
) -> Result<()> {
    let listener = TcpListener::bind((env.bind_ip, port)).with_context(|| format!("binding TCP port {port}"))?;
    let udp = Arc::new(UdpSocket::bind((env.bind_ip, port)).with_context(|| format!("binding UDP port {port}"))?);
    let name = settings.lock().unwrap().device_name.clone();
    let core = Arc::new(Core {
        id,
        engine,
        settings,
        events,
        env,
        port,
        udp,
        pairing_mode: AtomicBool::new(false),
        sharing: AtomicBool::new(true),
        responding: AtomicBool::new(false),
        pair_failures: AtomicUsize::new(0),
        responder_stream: Mutex::new(None),
        live: Mutex::new(None),
        pending: AtomicUsize::new(0),
        trust_broken: Mutex::new(None),
        codes: Mutex::new(None),
        next_gen: AtomicU64::new(1),
        seen: Mutex::new(HashMap::new()),
        save_lock: Mutex::new(()),
        discovery: Mutex::new(None),
    });
    info!("listening on port {port} (TCP+UDP) as {}", core.id.device_id);
    core.ready();

    let c = core.clone();
    thread::Builder::new().name("conn-accept".into()).spawn(move || {
        for s in listener.incoming() {
            match s {
                Ok(s) => {
                    let (g, c2) = (Pending::new(&c), c.clone());
                    let _ = thread::Builder::new().name("conn-in".into()).spawn(move || c2.inbound(s, g));
                }
                Err(e) => {
                    warn!("accept failed: {e}");
                    thread::sleep(Duration::from_millis(100));
                }
            }
        }
    })?;

    let (input, inputs) = mpsc::channel();
    let tx = input.clone();
    thread::Builder::new().name("conn-cmds".into()).spawn(move || {
        for c in cmds {
            if tx.send(Input::Cmd(c)).is_err() {
                return;
            }
        }
    })?;

    if core.env.discovery {
        match Discovery::start(&core.id, &name, port) {
            Ok(d) => {
                let (tx, rx) = (input.clone(), d.events());
                *core.discovery.lock().unwrap() = Some(d);
                thread::Builder::new().name("conn-discovery".into()).spawn(move || {
                    while let Ok(s) = rx.recv() {
                        if tx.send(Input::Seen(s)).is_err() {
                            return;
                        }
                    }
                })?;
            }
            Err(e) => warn!("LAN discovery unavailable ({e:#}); the other computer's address can be entered by hand"),
        }
    }

    core.status();
    let (mut last_dial, mut attempt): (Option<Instant>, u64) = (None, 0);
    loop {
        match inputs.recv_timeout(Duration::from_millis(250)) {
            Ok(Input::Cmd(c)) => core.command(c),
            Ok(Input::Seen(s)) => core.seen(s),
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => {}
        }
        if last_dial.is_none_or(|t| t.elapsed() >= DIAL_INTERVAL) {
            if let Some((addr, rec)) = core.dial_target(attempt) {
                last_dial = Some(Instant::now());
                attempt += 1;
                let (g, c) = (Pending::new(&core), core.clone());
                let _ = thread::Builder::new().name("conn-dial".into()).spawn(move || {
                    if let Err(e) = c.resume_dial(addr, rec, g) {
                        debug!("reconnect via {addr}: {e:#}");
                    }
                });
            }
        }
    }
}

impl Core {
    fn emit(&self, ev: Event) {
        let _ = self.events.send(ev);
    }

    fn state(&self, live: bool) -> State {
        if self.trust_broken.lock().unwrap().is_some() {
            State::NeedsRepair
        } else if !self.sharing.load(Ordering::SeqCst) {
            State::Paused
        } else if live {
            State::Connected
        } else if self.settings.lock().unwrap().peer.is_some() {
            State::Connecting
        } else {
            State::Searching
        }
    }

    /// The first event: this device and the stored peer.
    fn ready(&self) {
        let ev = {
            let s = self.settings.lock().unwrap();
            Event::Ready {
                device_id: self.id.device_id.clone(),
                device_name: s.device_name.clone(),
                peer: s.peer.as_ref().map(|p| PeerSummary {
                    id: p.id.clone(),
                    name: p.name.clone(),
                    os: p.os,
                    edge: p.edge,
                }),
            }
        };
        self.emit(ev);
    }

    /// Emits the current state. Never call with `live` locked.
    fn status(&self) {
        let live = self.live.lock().unwrap().is_some();
        self.emit(Event::Status { state: self.state(live) });
    }

    fn save(&self) {
        let Some(path) = &self.env.config_path else { return };
        let _g = self.save_lock.lock().unwrap();
        let snapshot = self.settings.lock().unwrap().clone();
        if let Err(e) = snapshot.save(path) {
            warn!("cannot save settings: {e:#}");
        }
    }

    fn hello(&self, intent: Intent) -> Msg {
        Msg::Hello {
            version: VERSION,
            device_id: self.id.device_id.clone(),
            name: clamp_name(&self.settings.lock().unwrap().device_name),
            os: Os::current(),
            udp_port: self.port,
            intent,
        }
    }

    fn me_intro(&self) -> Introduce {
        Introduce {
            device_id: self.id.device_id.clone(),
            name: clamp_name(&self.settings.lock().unwrap().device_name),
            os: Os::current(),
            public_key: self.id.public_key,
        }
    }

    // ------------------------------------------------------------ control loop

    fn command(self: &Arc<Self>, c: Command) {
        match c {
            Command::PairingMode { on } => {
                if on {
                    self.pair_failures.store(0, Ordering::SeqCst);
                }
                self.pairing_mode.store(on, Ordering::SeqCst);
                if !on {
                    // Cancel a pairing in progress (it may be waiting up to CODE_WAIT).
                    if let Some(s) = self.responder_stream.lock().unwrap().take() {
                        let _ = s.shutdown(Shutdown::Both);
                    }
                }
            }
            Command::Pair { id, addr } => self.start_pairing(id, addr),
            Command::EnterCode { code } => {
                if let Some((_, tx)) = self.codes.lock().unwrap().as_ref() {
                    let _ = tx.send(code);
                }
            }
            Command::SetEdge { edge } => {
                let had = match self.settings.lock().unwrap().peer.as_mut() {
                    Some(p) => {
                        p.edge = edge;
                        // Until the peer acknowledges it; resent when a session goes live.
                        p.layout_dirty = true;
                        true
                    }
                    None => false,
                };
                if !had {
                    debug!("SetEdge without a paired device ignored");
                    return;
                }
                self.save();
                self.engine.set_edge(edge);
                if let Some(l) = self.live.lock().unwrap().as_ref() {
                    let _ = l.tcp.send(Msg::SetLayout { edge });
                }
            }
            Command::Unpair => {
                if let Some(l) = self.live.lock().unwrap().as_ref() {
                    let _ = l.tcp.send(Msg::Unpair);
                    // The peer closes when it gets it; close ourselves if it does not.
                    if let Ok(s) = l.stream.try_clone() {
                        let _ = thread::Builder::new().name("conn-unpair".into()).spawn(move || {
                            thread::sleep(UNPAIR_LINGER);
                            let _ = s.shutdown(Shutdown::Both);
                        });
                    }
                }
                self.forget_peer();
            }
            Command::SetSharing { on } => {
                self.sharing.store(on, Ordering::SeqCst);
                self.engine.set_sharing(on);
                self.status();
            }
            Command::RecordingHotkey { on } => self.engine.set_hotkey_recording(on),
            Command::SendFiles { paths, folder } => self.engine.send_files(paths, folder),
            Command::CancelFiles => self.engine.cancel_files(),
            Command::SecureAttention => self.engine.secure_attention(),
            Command::CancelPair => {
                // The dialer's code channel closes: it reports "cancelled" and hangs up.
                *self.codes.lock().unwrap() = None;
            }
            Command::UpdatePrefs { prefs } => self.update_prefs(prefs),
        }
    }

    fn update_prefs(&self, prefs: Prefs) {
        let (name, clipboard) = {
            let mut s = self.settings.lock().unwrap();
            let (old_name, old_clip) = (s.device_name.clone(), s.clipboard);
            prefs.apply(&mut s);
            (
                (s.device_name != old_name).then(|| s.device_name.clone()),
                (s.clipboard != old_clip).then_some(s.clipboard),
            )
        };
        self.save();
        if let Some(name) = name {
            if let Some(d) = self.discovery.lock().unwrap().as_ref() {
                if let Err(e) = d.rename(&self.id, &name, self.port) {
                    warn!("cannot announce the new device name: {e:#}");
                }
            }
        }
        if let Some(on) = clipboard {
            self.engine.set_clipboard(on);
        }
    }

    fn seen(&self, s: Seen) {
        match s {
            Seen::Found { id, name, os, addr } => {
                self.seen.lock().unwrap().insert(id.clone(), addr);
                self.emit(Event::Found { id, name, os, addr: addr.to_string() });
            }
            Seen::Lost { id } => {
                self.seen.lock().unwrap().remove(&id);
                self.emit(Event::Lost { id });
            }
        }
    }

    /// Where to reconnect now, if this device should dial at all.
    fn dial_target(&self, attempt: u64) -> Option<(SocketAddr, PeerRecord)> {
        let rec = self.settings.lock().unwrap().peer.clone()?;
        // The smaller device_id dials; the other only accepts.
        if self.id.device_id >= rec.id
            || self.trust_broken.lock().unwrap().is_some()
            || self.live.lock().unwrap().is_some()
            || self.pending.load(Ordering::SeqCst) > 0
        {
            return None;
        }
        let found = self.seen.lock().unwrap().get(&rec.id).copied();
        let addr = match (found, rec.last_addr) {
            (Some(a), Some(b)) => {
                if attempt.is_multiple_of(2) {
                    a
                } else {
                    b
                }
            }
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => return None,
        };
        Some((addr, rec))
    }

    fn start_pairing(self: &Arc<Self>, id: Option<String>, addr: Option<String>) {
        let target = match (addr, id) {
            (Some(a), _) => parse_addr(&a, self.port),
            (None, Some(id)) => self.seen.lock().unwrap().get(&id).copied(),
            (None, None) => None,
        };
        let Some(target) = target else {
            self.emit(Event::PairResult { ok: false, error: Some("unreachable".into()) });
            return;
        };
        let changed = self.trust_broken.lock().unwrap().take().is_some();
        if changed {
            self.status();
        }
        let gen = self.next_gen.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        // Replacing a pairing in progress: its code channel closes and it gives up.
        *self.codes.lock().unwrap() = Some((gen, tx));
        // The user is (re)pairing: the current session, if any, ends.
        if let Some(l) = self.live.lock().unwrap().as_ref() {
            let _ = l.stream.shutdown(Shutdown::Both);
        }
        let (g, me) = (Pending::new(self), self.clone());
        let _ = thread::Builder::new().name("conn-pair".into()).spawn(move || me.pair_dial(target, rx, gen, g));
    }

    // ------------------------------------------------------------ peer record

    /// Stores a freshly paired device, replacing any previous one, and announces it.
    /// `None` if its device id is not derived from its key (the dial rule relies on that).
    /// The initiator's edge is the one both sides end up with: it is marked `layout_dirty`
    /// and sent as `SetLayout` when the session goes live; the responder adopts the opposite.
    fn store_peer(&self, them: Introduce, addr: SocketAddr, initiator: bool) -> Option<PeerRecord> {
        let default_edge = if initiator { Edge::Right } else { Edge::Left };
        if !id_matches_key(&them.device_id, &them.public_key) {
            warn!("pairing: the other device's id does not match its key; refusing it");
            return None;
        }
        let rec = {
            let mut s = self.settings.lock().unwrap();
            let edge = match &s.peer {
                Some(p) if p.id == them.device_id => p.edge,
                _ => default_edge,
            };
            let rec = PeerRecord {
                id: them.device_id,
                name: clamp_name(&them.name),
                os: them.os,
                public_key: them.public_key,
                edge,
                last_addr: Some(addr),
                layout_dirty: initiator,
            };
            s.peer = Some(rec.clone());
            rec
        };
        self.save();
        *self.trust_broken.lock().unwrap() = None;
        self.engine.set_edge(rec.edge);
        info!("paired with {} ({})", rec.name, rec.id);
        self.emit(Event::PairResult { ok: true, error: None });
        self.emit(Event::Paired {
            peer: PeerSummary { id: rec.id.clone(), name: rec.name.clone(), os: rec.os, edge: rec.edge },
        });
        Some(rec)
    }

    fn forget_peer(&self) {
        let had = self.settings.lock().unwrap().peer.take();
        self.save();
        *self.trust_broken.lock().unwrap() = None;
        if let Some(p) = had {
            info!("unpaired from {} ({})", p.name, p.id);
        }
        self.emit(Event::Unpaired);
        self.emit(Event::Status { state: self.state(false) });
    }

    fn update_last_addr(&self, id: &str, addr: SocketAddr) {
        let changed = match self.settings.lock().unwrap().peer.as_mut() {
            Some(p) if p.id == id && p.last_addr != Some(addr) => {
                p.last_addr = Some(addr);
                true
            }
            _ => false,
        };
        if changed {
            self.save();
        }
    }

    /// Only from our own reconnect attempts: the stored peer answered `PairRejected` (it no
    /// longer trusts us), or its address answered with a new identity under the same name and
    /// OS (reinstalled). Emitted once; auto-dial stays off and the state stays NeedsRepair
    /// until `Pair`, `Unpair` or an engine restart (the flag is not persisted).
    fn trust_broken(&self, peer_id: &str) {
        {
            let mut tb = self.trust_broken.lock().unwrap();
            if tb.is_some() {
                return;
            }
            *tb = Some(peer_id.to_string());
        }
        warn!("the paired device {peer_id} no longer matches its stored key: pair again");
        self.emit(Event::TrustBroken { peer_id: peer_id.to_string() });
        self.emit(Event::Status { state: State::NeedsRepair });
    }

    /// The peer moved its layout edge: ours is the opposite one.
    /// Acknowledges it over `tcp`. When both sides changed the layout without the other
    /// confirming it (both dirty), the smaller device_id's edge wins: that side ignores the
    /// peer's `SetLayout`, and the peer adopts the winner's when it arrives.
    fn peer_layout(&self, edge: Edge, tcp: &Sender<Msg>) {
        let mine = edge.opposite();
        {
            let mut s = self.settings.lock().unwrap();
            let Some(p) = s.peer.as_mut() else { return };
            if p.layout_dirty && self.id.device_id < p.id {
                debug!("layout conflict: keeping this side's edge {:?}", p.edge);
                return;
            }
            p.edge = mine;
            p.layout_dirty = false;
        }
        self.save();
        self.engine.set_edge(mine);
        let _ = tcp.send(Msg::LayoutAck { edge });
        self.emit(Event::LayoutChanged { edge: mine });
    }

    /// The peer applied our `SetLayout { edge }`: no need to resend it, unless the edge has
    /// changed again since.
    fn layout_acked(&self, edge: Edge) {
        let changed = match self.settings.lock().unwrap().peer.as_mut() {
            Some(p) if p.layout_dirty && p.edge == edge => {
                p.layout_dirty = false;
                true
            }
            _ => false,
        };
        if changed {
            self.save();
        }
    }

    // ------------------------------------------------------------ connections

    /// Dialer side of pairing, started by `Command::Pair`.
    fn pair_dial(self: &Arc<Self>, addr: SocketAddr, codes: Receiver<String>, gen: u64, guard: Pending) {
        let r = self.pair_dial_inner(addr, &codes);
        {
            let mut c = self.codes.lock().unwrap();
            if c.as_ref().map(|(g, _)| *g) == Some(gen) {
                *c = None;
            }
        }
        match r {
            Ok(Some((s, rec, dest))) => {
                if let Err(e) = self.secure(s, rec, dest, true, guard) {
                    warn!("session with {addr} ended: {e:#}");
                }
            }
            Ok(None) => {}
            Err(reason) => self.emit(Event::PairResult { ok: false, error: Some(reason.into()) }),
        }
    }

    /// `Ok(None)`: the attempts ran out (each failure was already reported).
    fn pair_dial_inner(
        &self,
        addr: SocketAddr,
        codes: &Receiver<String>,
    ) -> Result<Option<(TcpStream, PeerRecord, SocketAddr)>, &'static str> {
        let mut s = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).map_err(|e| {
            warn!("pairing: cannot reach {addr}: {e}");
            "unreachable"
        })?;
        let io_fail = |e: io::Error| {
            warn!("pairing with {addr}: {e}");
            "failed"
        };
        handshake_timeouts(&s).map_err(io_fail)?;
        write_msg(&mut s, &self.hello(Intent::Pair)).map_err(io_fail)?;
        let h = read_hello(&mut s).map_err(|e| {
            warn!("pairing with {addr}: {e}");
            if matches!(e, HelloError::Version(_)) {
                "version"
            } else {
                "failed"
            }
        })?;
        if h.device_id == self.id.device_id {
            warn!("pairing: {addr} is this device");
            return Err("failed");
        }
        match read_msg(&mut s).map_err(io_fail)? {
            Msg::Accepted => {}
            Msg::PairRejected => {
                info!("{} is not accepting pairing requests (open 'connect a new device' there)", h.name);
                return Err("rejected");
            }
            _ => return Err("failed"),
        }
        self.emit(Event::PairNeedsCode { peer_name: h.name.clone() });
        let me = self.me_intro();
        let dest = SocketAddr::new(addr.ip(), h.udp_port);
        for attempt in 1..=MAX_PAIR_ATTEMPTS {
            let code = wait_for_code(&s, codes)?;
            match pairing::initiate(&mut s, &me, code.trim()) {
                Ok(them) => {
                    let rec = self.store_peer(them, addr, true).ok_or("failed")?;
                    return Ok(Some((s, rec, dest)));
                }
                Err(PairError::WrongCode) => {
                    info!("pairing: wrong code (attempt {attempt} of {MAX_PAIR_ATTEMPTS})");
                    let error = if attempt == MAX_PAIR_ATTEMPTS { "too_many_attempts" } else { "wrong_code" };
                    self.emit(Event::PairResult { ok: false, error: Some(error.into()) });
                }
                Err(e) => {
                    warn!("pairing with {addr} failed: {e}");
                    return Err("failed");
                }
            }
        }
        Ok(None) // dropping `s` closes the connection
    }

    fn inbound(self: &Arc<Self>, s: TcpStream, guard: Pending) {
        let from = s.peer_addr().map(|a| a.to_string()).unwrap_or_default();
        if let Err(e) = self.inbound_inner(s, guard) {
            warn!("connection from {from}: {e:#}");
        }
    }

    fn inbound_inner(self: &Arc<Self>, mut s: TcpStream, guard: Pending) -> Result<()> {
        handshake_timeouts(&s)?;
        let ip = s.peer_addr()?.ip();
        write_msg(&mut s, &self.hello(Intent::Resume))?;
        let h = read_hello(&mut s)?;
        if h.device_id == self.id.device_id {
            bail!("connection from this device itself");
        }
        let dest = SocketAddr::new(ip, h.udp_port);
        match h.intent {
            Intent::Pair => self.respond_pairing(s, h, dest, guard),
            Intent::Resume => {
                // The stored peer is accepted (and must pass Noise KK) whatever our
                // needs-repair flag says; the flag only stops our own dialing.
                let rec = self.settings.lock().unwrap().peer.clone();
                match rec {
                    Some(rec) if rec.id == h.device_id => {
                        write_msg(&mut s, &Msg::Accepted)?;
                        self.secure(s, rec, dest, false, guard)
                    }
                    _ => {
                        let _ = write_msg(&mut s, &Msg::PairRejected);
                        bail!("refused a reconnect from {} ({}): not the trusted device", h.name, h.device_id)
                    }
                }
            }
        }
    }

    /// Listener side of pairing: only while the GUI has pairing mode on.
    fn respond_pairing(
        self: &Arc<Self>,
        mut s: TcpStream,
        h: PeerHello,
        dest: SocketAddr,
        guard: Pending,
    ) -> Result<()> {
        if !self.pairing_mode.load(Ordering::SeqCst) || self.responding.swap(true, Ordering::SeqCst) {
            // Nothing is shown and no event is emitted.
            let _ = write_msg(&mut s, &Msg::PairRejected);
            debug!("pairing request from {} rejected (not in pairing mode)", h.device_id);
            return Ok(());
        }
        *self.responder_stream.lock().unwrap() = s.try_clone().ok();
        // Pairing mode may have been turned off between the check and registering the stream.
        let r =
            if self.pairing_mode.load(Ordering::SeqCst) { self.respond_attempts(&mut s, &h.name) } else { Ok(None) };
        *self.responder_stream.lock().unwrap() = None;
        self.responding.store(false, Ordering::SeqCst);
        let cancelled = !self.pairing_mode.load(Ordering::SeqCst);
        match r {
            Ok(Some(_)) | Err(_) if cancelled => {
                info!("pairing cancelled (pairing mode turned off)");
                self.emit(Event::PairResult { ok: false, error: Some("cancelled".into()) });
                Ok(())
            }
            Ok(Some(them)) => match self.store_peer(them, dest, false) {
                Some(rec) => self.secure(s, rec, dest, false, guard),
                None => {
                    self.emit(Event::PairResult { ok: false, error: Some("failed".into()) });
                    Ok(())
                }
            },
            Ok(None) => Ok(()),
            Err(e) => {
                self.emit(Event::PairResult { ok: false, error: Some("failed".into()) });
                Err(e)
            }
        }
    }

    /// `peer_name`: the requester's `Hello` name (already clamped), shown with the code.
    fn respond_attempts(&self, s: &mut TcpStream, peer_name: &str) -> Result<Option<Introduce>> {
        write_msg(s, &Msg::Accepted)?;
        let code = pairing::new_code();
        self.emit(Event::PairCode { code: code.clone(), peer_name: peer_name.to_string() });
        let me = self.me_intro();
        for attempt in 1..=MAX_PAIR_ATTEMPTS {
            // The person on the other side is typing the code: wait without the 10 s limit
            // until their first pairing message arrives.
            s.set_read_timeout(Some(CODE_WAIT))?;
            if s.peek(&mut [0u8; 1]).context("waiting for the code")? == 0 {
                if !self.pairing_mode.load(Ordering::SeqCst) {
                    bail!("cancelled"); // our own PairingMode{on:false} cut the stream
                }
                info!("pairing: the other device cancelled the request");
                self.emit(Event::PairResult { ok: false, error: Some("cancelled".into()) });
                return Ok(None);
            }
            s.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
            match pairing::respond(s, &me, &code) {
                Ok(them) => return Ok(Some(them)),
                Err(PairError::WrongCode) => {
                    info!("pairing: wrong code entered on the other device (attempt {attempt} of {MAX_PAIR_ATTEMPTS})");
                    let error = if attempt == MAX_PAIR_ATTEMPTS { "too_many_attempts" } else { "wrong_code" };
                    if self.failed_attempt(error) {
                        return Ok(None);
                    }
                }
                // Our sealed message may already be out, enough for the requester to test
                // its guess offline: hanging up (or any other failure) costs an attempt too.
                Err(PairError::AfterSpake(e)) => {
                    if !self.pairing_mode.load(Ordering::SeqCst) {
                        bail!("cancelled"); // our own PairingMode{on:false} cut the stream
                    }
                    info!("pairing: the other device broke off after the key exchange ({e})");
                    self.failed_attempt("failed");
                    return Ok(None);
                }
                Err(e) => return Err(anyhow!("pairing failed: {e}")),
            }
        }
        Ok(None)
    }

    /// A pairing attempt that got as far as the key exchange failed: hold the requester for
    /// `WRONG_CODE_DELAY`, report it, and count it toward `MAX_PAIR_FAILURES`. `true` when
    /// that limit is reached (pairing mode is then off).
    fn failed_attempt(&self, error: &str) -> bool {
        thread::sleep(WRONG_CODE_DELAY);
        self.emit(Event::PairResult { ok: false, error: Some(error.into()) });
        if self.pair_failures.fetch_add(1, Ordering::SeqCst) + 1 < MAX_PAIR_FAILURES {
            return false;
        }
        warn!("{MAX_PAIR_FAILURES} failed pairing attempts (wrong codes or hang-ups after the key exchange): pairing mode turned off");
        self.pairing_mode.store(false, Ordering::SeqCst);
        self.emit(Event::PairingModeOff { reason: "too_many_attempts".into() });
        true
    }

    /// Dialer side of a reconnect to the stored peer.
    fn resume_dial(self: &Arc<Self>, addr: SocketAddr, rec: PeerRecord, guard: Pending) -> Result<()> {
        let mut s = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
        handshake_timeouts(&s)?;
        write_msg(&mut s, &self.hello(Intent::Resume))?;
        let h = read_hello(&mut s)?;
        if h.device_id != rec.id {
            if h.name == rec.name && h.os == rec.os {
                // Same computer, new identity: it was reinstalled (or its key file was lost).
                self.trust_broken(&rec.id);
                bail!("{} answers at {addr} with a new identity", rec.name);
            }
            bail!("a different device ({}) answers at {addr}", h.device_id);
        }
        match read_msg(&mut s)? {
            Msg::Accepted => {}
            Msg::PairRejected => {
                self.trust_broken(&rec.id);
                bail!("{} no longer trusts this device", rec.name);
            }
            _ => bail!("unexpected reply to Hello"),
        }
        let dest = SocketAddr::new(addr.ip(), h.udp_port);
        self.secure(s, rec, dest, true, guard)
    }

    /// Noise KK with the trusted `rec`, then the session until it ends.
    fn secure(
        self: &Arc<Self>,
        mut s: TcpStream,
        rec: PeerRecord,
        dest: SocketAddr,
        initiator: bool,
        guard: Pending,
    ) -> Result<()> {
        let keys = match secure::handshake(&mut s, &self.id, &rec.public_key, initiator) {
            Ok(k) => k,
            // Anyone can claim the stored id and send garbage, and a reset can hit any
            // handshake: a failed handshake is only a failed connection, never TrustBroken.
            Err(HandshakeError::BadPeerKey) => {
                bail!("Noise handshake claiming to be {} failed: the keys do not match", rec.name)
            }
            Err(e) => bail!("Noise handshake with {} failed: {e}", rec.name),
        };
        let session = u32::from_be_bytes([
            keys.handshake_hash[0],
            keys.handshake_hash[1],
            keys.handshake_hash[2],
            keys.handshake_hash[3],
        ]);
        let secure::Keys { tx, mut rx, udp, .. } = keys;
        let (tcp, tcp_rx) = mpsc::channel();
        // Our first encrypted message proves to the peer that we completed the handshake.
        let _ = tcp.send(Msg::Heartbeat);
        let w = s.try_clone()?;
        thread::Builder::new().name("conn-writer".into()).spawn(move || writer_loop_with(w, tcp_rx, tx))?;
        // Connected only once the peer proves it holds the session keys: a replayed
        // handshake message completes the handshake but can never produce this.
        let first = rx.read_msg(&mut s).context("no encrypted message after the handshake")?;
        s.set_read_timeout(Some(PEER_TIMEOUT))?;
        s.set_write_timeout(None)?;

        let gen = self.next_gen.fetch_add(1, Ordering::SeqCst);
        let killer = s.try_clone()?;
        let close: Closer = Arc::new(move || {
            let _ = killer.shutdown(Shutdown::Both);
        });
        let edge = self.settings.lock().unwrap().peer.as_ref().map(|p| p.edge).unwrap_or(rec.edge);
        {
            let mut live = self.live.lock().unwrap();
            // The record may have changed while this connection was being set up (Unpair, or
            // a new pairing): a session with a device that is no longer trusted never goes live.
            let current = self
                .settings
                .lock()
                .unwrap()
                .peer
                .as_ref()
                .is_some_and(|p| p.id == rec.id && p.public_key == rec.public_key);
            if !current {
                drop(live);
                let _ = s.shutdown(Shutdown::Both);
                bail!("{} is no longer the paired device: dropping its connection", rec.name);
            }
            if let Some(old) = live.take() {
                info!("a newer session replaces the current one");
                let _ = old.stream.shutdown(Shutdown::Both);
                self.engine.on_disconnected();
            }
            self.engine.on_connected(SessionInfo {
                tcp: tcp.clone(),
                udp: self.udp.clone(),
                udp_dest: dest,
                session,
                keys: udp,
                peer_os: rec.os,
                edge,
                wins_ties: self.id.device_id < rec.id,
                close,
            });
            *live = Some(Live { gen, tcp: tcp.clone(), stream: s.try_clone()? });
        }
        drop(guard);
        // A layout change the peer has not confirmed (made offline, or this side started
        // the pairing) goes out first, before anything from the peer is handled.
        let pending_layout = self.settings.lock().unwrap().peer.as_ref().filter(|p| p.layout_dirty).map(|p| p.edge);
        if let Some(edge) = pending_layout {
            let _ = tcp.send(Msg::SetLayout { edge });
        }
        drop(tcp);
        self.update_last_addr(&rec.id, dest);
        self.status();
        info!("connected to {} ({dest}), encrypted", rec.name);

        let r = self.read_loop(&mut s, &mut rx, gen, first);
        let was_live = {
            let mut live = self.live.lock().unwrap();
            if live.as_ref().map(|l| l.gen) == Some(gen) {
                *live = None;
                true
            } else {
                false
            }
        };
        let _ = s.shutdown(Shutdown::Both);
        if was_live {
            self.engine.on_disconnected();
            self.status();
            info!("disconnected from {}", rec.name);
        }
        r
    }

    fn read_loop(&self, s: &mut TcpStream, rx: &mut SecureReader, gen: u64, first: Msg) -> Result<()> {
        let mut m = first;
        loop {
            match m {
                Msg::SetLayout { edge } => {
                    let tcp = self.live.lock().unwrap().as_ref().filter(|l| l.gen == gen).map(|l| l.tcp.clone());
                    if let Some(tcp) = tcp {
                        self.peer_layout(edge, &tcp);
                    }
                }
                Msg::LayoutAck { edge } => {
                    let is_live = self.live.lock().unwrap().as_ref().map(|l| l.gen) == Some(gen);
                    if is_live {
                        self.layout_acked(edge);
                    }
                }
                Msg::Unpair => {
                    info!("the other device unpaired");
                    self.forget_peer();
                    return Ok(());
                }
                Msg::Heartbeat
                | Msg::Hello { .. }
                | Msg::Accepted
                | Msg::PairRejected
                | Msg::PairSpake { .. }
                | Msg::PairSealed { .. }
                | Msg::PairFailed => {}
                other => {
                    let live = self.live.lock().unwrap();
                    if live.as_ref().map(|l| l.gen) == Some(gen) {
                        self.engine.on_msg(other);
                    }
                }
            }
            m = rx.read_msg(s)?;
        }
    }
}

/// Dialer side: waits up to `CODE_WAIT` for the person to type the code, watching the
/// stream meanwhile so a responder that hangs up (cancel, window closed) ends the wait
/// at once with "cancelled".
fn wait_for_code(s: &TcpStream, codes: &Receiver<String>) -> Result<String, &'static str> {
    let deadline = Instant::now() + CODE_WAIT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("timeout");
        }
        match codes.recv_timeout(left.min(CODE_POLL)) {
            Ok(c) => return Ok(c),
            Err(RecvTimeoutError::Disconnected) => return Err("cancelled"),
            Err(RecvTimeoutError::Timeout) => {}
        }
        if peer_hung_up(s) {
            info!("pairing: the other device ended the request");
            return Err("cancelled");
        }
    }
}

/// A non-blocking look at the stream: true on EOF or a broken connection.
fn peer_hung_up(s: &TcpStream) -> bool {
    if s.set_nonblocking(true).is_err() {
        return true;
    }
    let r = s.peek(&mut [0u8; 1]);
    let gone = s.set_nonblocking(false).is_err();
    match r {
        Ok(0) => true,
        Ok(_) => gone, // unexpected data: left for the pairing exchange to reject
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => gone,
        Err(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PeerRecord;
    use crate::identity::NOISE_PARAMS;
    use crate::ipc::State;
    use crate::protocol::{read_msg, write_msg, Intent, VERSION};
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    fn ident() -> Identity {
        let kp = snow::Builder::new(NOISE_PARAMS.parse().unwrap()).generate_keypair().unwrap();
        Identity {
            device_id: hex::encode(&kp.public[..8]),
            private_key: kp.private.try_into().unwrap(),
            public_key: kp.public.try_into().unwrap(),
        }
    }

    /// Two identities, the one with the smaller device_id first.
    fn ordered() -> (Identity, Identity) {
        let (a, b) = (ident(), ident());
        if a.device_id < b.device_id {
            (a, b)
        } else {
            (b, a)
        }
    }

    /// A port free for both TCP and UDP on loopback.
    fn free_port() -> u16 {
        loop {
            let t = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let p = t.local_addr().unwrap().port();
            if UdpSocket::bind((Ipv4Addr::LOCALHOST, p)).is_ok() {
                return p;
            }
        }
    }

    #[derive(Default)]
    struct Fake {
        connected: AtomicUsize,
        disconnected: AtomicUsize,
        edges: Mutex<Vec<Edge>>,
        clipboard: Mutex<Vec<bool>>,
        hotkey_recording: Mutex<Vec<bool>>,
        files: Mutex<Vec<(Vec<String>, bool)>>,
        file_cancels: AtomicUsize,
        secure_attentions: AtomicUsize,
    }

    impl EngineLink for Fake {
        fn on_connected(&self, _s: SessionInfo) {
            self.connected.fetch_add(1, Ordering::SeqCst);
        }
        fn on_msg(&self, _m: Msg) {}
        fn on_disconnected(&self) {
            self.disconnected.fetch_add(1, Ordering::SeqCst);
        }
        fn set_edge(&self, edge: Edge) {
            self.edges.lock().unwrap().push(edge);
        }
        fn set_clipboard(&self, on: bool) {
            self.clipboard.lock().unwrap().push(on);
        }
        fn set_hotkey_recording(&self, on: bool) {
            self.hotkey_recording.lock().unwrap().push(on);
        }
        fn send_files(&self, paths: Vec<String>, folder: bool) {
            self.files.lock().unwrap().push((paths, folder));
        }
        fn cancel_files(&self) {
            self.file_cancels.fetch_add(1, Ordering::SeqCst);
        }
        fn secure_attention(&self) {
            self.secure_attentions.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct Node {
        id: Identity,
        port: u16,
        settings: Arc<Mutex<Settings>>,
        cmds: Sender<Command>,
        events: Receiver<Event>,
        engine: Arc<Fake>,
        path: PathBuf,
        /// The node's first event.
        ready: Event,
    }

    impl Node {
        fn addr(&self) -> SocketAddr {
            SocketAddr::new(Ipv4Addr::LOCALHOST.into(), self.port)
        }

        fn cmd(&self, c: Command) {
            self.cmds.send(c).unwrap();
        }

        /// Waits for the first event matching `f`, discarding the others.
        fn wait(&self, secs: u64, f: impl Fn(&Event) -> bool) -> Option<Event> {
            let deadline = Instant::now() + Duration::from_secs(secs);
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                match self.events.recv_timeout(left) {
                    Ok(e) if f(&e) => return Some(e),
                    Ok(_) => {}
                    Err(_) => return None,
                }
            }
        }

        /// Every event within `secs`.
        fn collect(&self, secs: u64) -> Vec<Event> {
            let deadline = Instant::now() + Duration::from_secs(secs);
            let mut v = Vec::new();
            while let Ok(e) = self.events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                v.push(e);
            }
            v
        }

        fn peer(&self) -> Option<PeerRecord> {
            self.settings.lock().unwrap().peer.clone()
        }

        fn saved_peer(&self) -> Option<PeerRecord> {
            Settings::load(&self.path).unwrap().peer
        }

        /// The saved peer record, or `None` when it is missing or the file is mid-write.
        fn try_saved_peer(&self) -> Option<PeerRecord> {
            Settings::load(&self.path).ok().and_then(|s| s.peer)
        }

        /// Polls `f` until it is true or `secs` pass; for state the engine updates on its own
        /// thread, where a fixed sleep is too short on a slow machine and too long on a fast one.
        fn until(&self, secs: u64, f: impl Fn() -> bool) -> bool {
            let deadline = Instant::now() + Duration::from_secs(secs);
            while Instant::now() < deadline {
                if f() {
                    return true;
                }
                thread::sleep(Duration::from_millis(20));
            }
            f()
        }
    }

    fn start(id: Identity, peer: Option<PeerRecord>) -> Node {
        let name = format!("dev-{}", &id.device_id[..4]);
        start_with(id, peer, name)
    }

    fn start_with(id: Identity, peer: Option<PeerRecord>, name: String) -> Node {
        let dir = std::env::temp_dir().join(format!("lkvm-conn-{}-{}", id.device_id, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("config.toml");
        Settings { device_name: name, peer, ..Settings::default() }.save(&path).unwrap();
        launch(id, path)
    }

    /// Runs a node on the settings already saved at `path` (a restart when another node used it).
    fn launch(id: Identity, path: PathBuf) -> Node {
        let port = free_port();
        let settings = Arc::new(Mutex::new(Settings::load(&path).unwrap()));
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let engine = Arc::new(Fake::default());
        let env = Env { config_path: Some(path.clone()), discovery: false, bind_ip: Ipv4Addr::LOCALHOST.into() };
        let (e, i, s) = (engine.clone() as Arc<dyn EngineLink>, id.clone(), settings.clone());
        thread::spawn(move || run(e, i, s, cmd_rx, port, ev_tx, env).unwrap());
        // Ready comes first, after the ports are bound; then the first status.
        let ready = ev_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(ready, Event::Ready { .. }), "{ready:?}");
        let second = ev_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(second, Event::Status { .. }), "{second:?}");
        Node { id, port, settings, cmds: cmd_tx, events: ev_rx, engine, path, ready }
    }

    fn record(of: &Identity, addr: Option<SocketAddr>, edge: Edge) -> PeerRecord {
        PeerRecord {
            id: of.device_id.clone(),
            name: format!("dev-{}", &of.device_id[..4]),
            os: Os::current(),
            public_key: of.public_key,
            edge,
            last_addr: addr,
            layout_dirty: false,
        }
    }

    fn connected(e: &Event) -> bool {
        matches!(e, Event::Status { state: State::Connected })
    }

    /// Starts two nodes that already trust each other; the smaller id dials the larger.
    fn paired_nodes() -> (Node, Node) {
        let (small, large) = ordered();
        let b = start(large.clone(), Some(record(&small, None, Edge::Left)));
        let a = start(small, Some(record(&large, Some(b.addr()), Edge::Right)));
        assert!(a.wait(10, connected).is_some(), "a never connected");
        assert!(b.wait(10, connected).is_some(), "b never connected");
        (a, b)
    }

    fn pair_code(n: &Node) -> String {
        match n.wait(10, |e| matches!(e, Event::PairCode { .. })) {
            Some(Event::PairCode { code, .. }) => code,
            other => panic!("no PairCode: {other:?}"),
        }
    }

    #[test]
    fn pair_then_session() {
        let (a, b) = (start(ident(), None), start(ident(), None));
        b.cmd(Command::PairingMode { on: true });
        a.cmd(Command::Pair { id: None, addr: Some(b.addr().to_string()) });
        assert!(a.wait(10, |e| matches!(e, Event::PairNeedsCode { .. })).is_some());
        let code = pair_code(&b);
        a.cmd(Command::EnterCode { code });
        for (n, other) in [(&a, &b), (&b, &a)] {
            match n.wait(10, |e| matches!(e, Event::Paired { .. })) {
                Some(Event::Paired { peer }) => assert_eq!(peer.id, other.id.device_id),
                e => panic!("no Paired: {e:?}"),
            }
            assert!(n.wait(10, connected).is_some());
            let p = n.peer().unwrap();
            assert_eq!(p.id, other.id.device_id);
            assert_eq!(p.public_key, other.id.public_key);
            assert_eq!(n.saved_peer().unwrap().public_key, other.id.public_key);
            assert_eq!(n.engine.connected.load(Ordering::SeqCst), 1);
        }
        // The edges mirror each other.
        assert_eq!(a.peer().unwrap().edge, b.peer().unwrap().edge.opposite());
    }

    /// Pairs two fresh nodes; returns (requester, responder) once both are connected.
    fn pair_fresh() -> (Node, Node) {
        let (a, b) = (start(ident(), None), start(ident(), None));
        b.cmd(Command::PairingMode { on: true });
        a.cmd(Command::Pair { id: None, addr: Some(b.addr().to_string()) });
        assert!(a.wait(10, |e| matches!(e, Event::PairNeedsCode { .. })).is_some());
        a.cmd(Command::EnterCode { code: pair_code(&b) });
        assert!(a.wait(10, connected).is_some(), "a never connected");
        assert!(b.wait(10, connected).is_some(), "b never connected");
        (a, b)
    }

    #[test]
    fn ready_is_first_event() {
        let id = ident();
        let a = start_with(id.clone(), None, "Desk".into());
        assert_eq!(a.ready, Event::Ready { device_id: id.device_id, device_name: "Desk".into(), peer: None });
    }

    #[test]
    fn ready_carries_stored_peer() {
        let (a, b) = pair_fresh();
        let a2 = launch(a.id.clone(), a.path.clone());
        match &a2.ready {
            Event::Ready { device_id, peer: Some(p), .. } => {
                assert_eq!(device_id, &a.id.device_id);
                assert_eq!(p.id, b.id.device_id);
                assert_eq!(p.edge, a.peer().unwrap().edge);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    fn renamed_prefs(n: &Node) -> Prefs {
        let mut prefs = Prefs::of(&n.settings.lock().unwrap());
        prefs.device_name = "Renamed".into();
        prefs.clipboard = false;
        prefs
    }

    #[test]
    fn send_files_and_cancel_commands_reach_the_engine() {
        let a = start(ident(), None);
        a.cmd(Command::SendFiles { paths: vec!["/x/a.pdf".into(), "/x/b.pdf".into()], folder: false });
        a.cmd(Command::SendFiles { paths: vec!["/x/dir".into()], folder: true });
        a.cmd(Command::CancelFiles);
        thread::sleep(Duration::from_millis(300));
        let sent = a.engine.files.lock().unwrap().clone();
        assert_eq!(
            sent,
            [(vec!["/x/a.pdf".to_string(), "/x/b.pdf".to_string()], false), (vec!["/x/dir".to_string()], true)]
        );
        assert_eq!(a.engine.file_cancels.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn secure_attention_command_reaches_the_engine() {
        let a = start(ident(), None);
        a.cmd(Command::SecureAttention);
        thread::sleep(Duration::from_millis(300));
        assert_eq!(a.engine.secure_attentions.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn update_prefs_persists_and_keeps_peer() {
        let (a, b) = pair_fresh();
        a.cmd(Command::UpdatePrefs { prefs: renamed_prefs(&a) });
        thread::sleep(Duration::from_millis(300));
        let saved = Settings::load(&a.path).unwrap();
        assert_eq!(saved.device_name, "Renamed");
        assert!(!saved.clipboard);
        assert_eq!(saved.peer.map(|p| p.id), Some(b.id.device_id.clone()));
        assert_eq!(a.engine.clipboard.lock().unwrap().as_slice(), &[false]);
    }

    #[test]
    fn hotkey_recording_reaches_the_engine_and_the_hotkey_is_saved() {
        let a = start(ident(), None);
        a.cmd(Command::RecordingHotkey { on: true });
        let mut prefs = Prefs::of(&a.settings.lock().unwrap());
        prefs.switch_hotkey = crate::input::Hotkey::parse("alt+shift+f9");
        a.cmd(Command::UpdatePrefs { prefs });
        a.cmd(Command::RecordingHotkey { on: false });
        assert!(a.until(10, || a.engine.hotkey_recording.lock().unwrap().len() == 2));
        assert_eq!(a.engine.hotkey_recording.lock().unwrap().as_slice(), &[true, false]);
        assert!(a.until(10, || {
            Settings::load(&a.path).ok().is_some_and(|s| s.switch_hotkey == crate::input::Hotkey::parse("alt+shift+f9"))
        }));
        assert_eq!(a.settings.lock().unwrap().switch_hotkey, crate::input::Hotkey::parse("alt+shift+f9"));
    }

    #[test]
    fn update_prefs_without_peer() {
        let a = start(ident(), None);
        let mut prefs = renamed_prefs(&a);
        prefs.invert_scroll_y = true;
        a.cmd(Command::UpdatePrefs { prefs: prefs.clone() });
        thread::sleep(Duration::from_millis(300));
        let saved = Settings::load(&a.path).unwrap();
        assert_eq!(Prefs::of(&saved), prefs);
        assert_eq!(saved.peer, None);
    }

    #[test]
    fn cancel_pair_reports_cancelled() {
        let (a, b) = (start(ident(), None), start(ident(), None));
        b.cmd(Command::PairingMode { on: true });
        a.cmd(Command::Pair { id: None, addr: Some(b.addr().to_string()) });
        assert!(a.wait(10, |e| matches!(e, Event::PairNeedsCode { .. })).is_some());
        a.cmd(Command::CancelPair);
        let r = a.wait(5, |e| matches!(e, Event::PairResult { .. }));
        assert_eq!(r, Some(Event::PairResult { ok: false, error: Some("cancelled".into()) }));
        // With nothing in progress it does nothing.
        a.cmd(Command::CancelPair);
        assert_eq!(a.collect(1), vec![]);
    }

    #[test]
    fn pair_code_names_requester() {
        let (a, b) = (start_with(ident(), None, "Requester".into()), start(ident(), None));
        b.cmd(Command::PairingMode { on: true });
        a.cmd(Command::Pair { id: None, addr: Some(b.addr().to_string()) });
        match b.wait(10, |e| matches!(e, Event::PairCode { .. })) {
            Some(Event::PairCode { peer_name, .. }) => assert_eq!(peer_name, "Requester"),
            other => panic!("no PairCode: {other:?}"),
        }
    }

    #[test]
    fn wrong_code_three_times() {
        let (a, b) = (start(ident(), None), start(ident(), None));
        b.cmd(Command::PairingMode { on: true });
        a.cmd(Command::Pair { id: None, addr: Some(b.addr().to_string()) });
        assert!(a.wait(10, |e| matches!(e, Event::PairNeedsCode { .. })).is_some());
        let code = pair_code(&b);
        let wrong = format!("{:06}", (code.parse::<u32>().unwrap() + 1) % 1_000_000);
        for i in 0..3 {
            a.cmd(Command::EnterCode { code: wrong.clone() });
            let r = a.wait(10, |e| matches!(e, Event::PairResult { .. }));
            // The last attempt says the request is over.
            let expect = if i < 2 { "wrong_code" } else { "too_many_attempts" };
            assert_eq!(r, Some(Event::PairResult { ok: false, error: Some(expect.into()) }));
            let rb = b.wait(10, |e| matches!(e, Event::PairResult { .. }));
            assert_eq!(rb, Some(Event::PairResult { ok: false, error: Some(expect.into()) }));
        }
        // The request is over: the right code no longer does anything.
        a.cmd(Command::EnterCode { code });
        let late: Vec<Event> = a.collect(2).into_iter().chain(b.collect(0)).collect();
        assert!(
            !late.iter().any(|e| matches!(e, Event::Paired { .. } | Event::PairResult { ok: true, .. })),
            "{late:?}"
        );
        for n in [&a, &b] {
            assert_eq!(n.peer(), None);
            assert_eq!(n.saved_peer(), None);
            assert_eq!(n.engine.connected.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn rejects_pair_outside_pairing_mode() {
        let (a, b) = (start(ident(), None), start(ident(), None));
        b.collect(1); // startup status
        a.cmd(Command::Pair { id: None, addr: Some(b.addr().to_string()) });
        let r = a.wait(10, |e| matches!(e, Event::PairResult { .. } | Event::PairNeedsCode { .. }));
        assert_eq!(r, Some(Event::PairResult { ok: false, error: Some("rejected".into()) }));
        assert_eq!(b.collect(1), vec![], "responder must stay silent");

        // A raw third machine gets PairRejected on the wire too.
        let mut s = TcpStream::connect(b.addr()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let hello = Msg::Hello {
            version: VERSION,
            device_id: "00000000000000ff".into(),
            name: "x".into(),
            os: Os::Windows,
            udp_port: 1,
            intent: Intent::Pair,
        };
        write_msg(&mut s, &hello).unwrap();
        assert!(matches!(read_msg(&mut s).unwrap(), Msg::Hello { .. }));
        assert_eq!(read_msg(&mut s).unwrap(), Msg::PairRejected);
        assert_eq!(b.collect(1), vec![]);
        assert_eq!(b.peer(), None);
    }

    /// Accepts connections on a loopback port, counts them, and forwards each to `to`.
    fn counting_proxy(to: SocketAddr) -> (SocketAddr, Arc<AtomicUsize>) {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = l.local_addr().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let c = count.clone();
        thread::spawn(move || {
            for s in l.incoming().flatten() {
                c.fetch_add(1, Ordering::SeqCst);
                let Ok(up) = TcpStream::connect(to) else { continue };
                let pipe = |mut from: TcpStream, mut to: TcpStream| {
                    thread::spawn(move || {
                        let _ = std::io::copy(&mut from, &mut to);
                        let _ = to.shutdown(std::net::Shutdown::Both);
                    });
                };
                pipe(s.try_clone().unwrap(), up.try_clone().unwrap());
                pipe(up, s);
            }
        });
        (addr, count)
    }

    /// Rule 2: the stored peer answers our Resume with PairRejected (it no longer trusts us).
    #[test]
    fn trust_broken_rule2_rejected() {
        let (small, large) = ordered();
        let b = start(large.clone(), None); // B forgot A (unpaired while A was off)
        let (proxy, dials) = counting_proxy(b.addr());
        let a = start(small, Some(record(&large, Some(proxy), Edge::Right)));
        let r = a.wait(10, |e| matches!(e, Event::TrustBroken { .. }));
        assert_eq!(r, Some(Event::TrustBroken { peer_id: large.device_id.clone() }));
        let rest = a.collect(6);
        assert!(rest.contains(&Event::Status { state: State::NeedsRepair }), "{rest:?}");
        assert!(!rest.iter().any(|e| matches!(e, Event::TrustBroken { .. })), "emitted twice: {rest:?}");
        assert_eq!(dials.load(Ordering::SeqCst), 1, "kept dialing after TrustBroken");
        assert!(!rest.iter().any(connected));
        assert_eq!(a.engine.connected.load(Ordering::SeqCst), 0);
        // Unpair clears the state; the stale record is gone.
        a.cmd(Command::Unpair);
        assert!(a.wait(5, |e| *e == Event::Unpaired).is_some());
        assert_eq!(a.peer(), None);
    }

    /// Rule 3: the stored peer's address answers with a new identity but the same name and OS
    /// (the computer was reinstalled).
    #[test]
    fn trust_broken_rule3() {
        let (small, large) = ordered();
        let rec = record(&large, None, Edge::Right);
        let reinstalled = start_with(ident(), None, rec.name.clone());
        let a = start(small, Some(PeerRecord { last_addr: Some(reinstalled.addr()), ..rec }));
        let r = a.wait(10, |e| matches!(e, Event::TrustBroken { .. }));
        assert_eq!(r, Some(Event::TrustBroken { peer_id: large.device_id.clone() }));
        let rest = a.collect(4);
        assert!(!rest.iter().any(|e| matches!(e, Event::TrustBroken { .. })), "emitted twice: {rest:?}");
        // A different computer (other name) at that address is not a broken trust.
        let (small, large) = ordered();
        let stranger = start(ident(), None);
        let a = start(small, Some(record(&large, Some(stranger.addr()), Edge::Right)));
        let evs = a.collect(5);
        assert!(!evs.iter().any(|e| matches!(e, Event::TrustBroken { .. })), "{evs:?}");
    }

    /// C1: a third party claiming the stored peer's id and sending a garbage handshake
    /// message is just a failed connection; the real peers still connect.
    #[test]
    fn garbage_msg1_does_not_break_trust() {
        let (small, large) = ordered();
        let b = start(large.clone(), Some(record(&small, None, Edge::Left)));
        let mut s = TcpStream::connect(b.addr()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let hello = Msg::Hello {
            version: VERSION,
            device_id: small.device_id.clone(),
            name: "x".into(),
            os: Os::current(),
            udp_port: 1,
            intent: Intent::Resume,
        };
        write_msg(&mut s, &hello).unwrap();
        assert!(matches!(read_msg(&mut s).unwrap(), Msg::Hello { .. }));
        assert_eq!(read_msg(&mut s).unwrap(), Msg::Accepted);
        let garbage = [0u8; 48];
        s.write_all(&(garbage.len() as u16).to_be_bytes()).unwrap();
        s.write_all(&garbage).unwrap();
        let mut b1 = [0u8; 1];
        let _ = s.read(&mut b1); // B hangs up
        drop(s);
        let a = start(small, Some(record(&large, Some(b.addr()), Edge::Right)));
        assert!(a.wait(10, connected).is_some(), "real peers must still connect");
        let evs: Vec<Event> = b.collect(1);
        assert!(
            !evs.iter().any(|e| matches!(e, Event::TrustBroken { .. } | Event::Status { state: State::NeedsRepair })),
            "{evs:?}"
        );
        assert_eq!(b.engine.connected.load(Ordering::SeqCst), 1);
    }

    /// I3: Unpair while a reconnect is mid-handshake: that connection must not go live.
    #[test]
    fn unpair_during_handshake_does_not_go_live() {
        let (small, large) = ordered();
        let b = start(large.clone(), Some(record(&small, None, Edge::Left)));
        let mut s = TcpStream::connect(b.addr()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let hello = Msg::Hello {
            version: VERSION,
            device_id: small.device_id.clone(),
            name: "x".into(),
            os: Os::current(),
            udp_port: 1,
            intent: Intent::Resume,
        };
        write_msg(&mut s, &hello).unwrap();
        assert!(matches!(read_msg(&mut s).unwrap(), Msg::Hello { .. }));
        assert_eq!(read_msg(&mut s).unwrap(), Msg::Accepted);
        let mut keys = crate::secure::handshake(&mut s, &small, &large.public_key, true).ok().unwrap();
        // B now waits for our first encrypted message; meanwhile the user unpairs.
        b.cmd(Command::Unpair);
        assert!(b.wait(5, |e| *e == Event::Unpaired).is_some());
        keys.tx.write_msg(&mut s, &Msg::Heartbeat).unwrap();
        let evs = b.collect(2);
        assert!(!evs.iter().any(connected), "{evs:?}");
        assert_eq!(b.engine.connected.load(Ordering::SeqCst), 0);
        assert_eq!(b.peer(), None);
    }

    /// I1: wrong codes are counted over the whole pairing-mode session; after 10 pairing
    /// mode turns itself off until the GUI turns it on again.
    #[test]
    fn pairing_mode_closes_after_10_failures() {
        let (a, b) = (start(ident(), None), start(ident(), None));
        b.cmd(Command::PairingMode { on: true });
        let mut failures = 0;
        while failures < 10 {
            a.cmd(Command::Pair { id: None, addr: Some(b.addr().to_string()) });
            assert!(a.wait(10, |e| matches!(e, Event::PairNeedsCode { .. })).is_some(), "after {failures} failures");
            let code = pair_code(&b);
            let wrong = format!("{:06}", (code.parse::<u32>().unwrap() + 1) % 1_000_000);
            for i in 0..3 {
                if failures == 10 {
                    break;
                }
                let started = Instant::now();
                a.cmd(Command::EnterCode { code: wrong.clone() });
                let r = a.wait(15, |e| matches!(e, Event::PairResult { .. }));
                let expect = if i < 2 { "wrong_code" } else { "too_many_attempts" };
                assert_eq!(r, Some(Event::PairResult { ok: false, error: Some(expect.into()) }));
                // The responder holds each wrong code for a second before it goes on.
                assert!(b.wait(5, |e| matches!(e, Event::PairResult { .. })).is_some());
                assert!(started.elapsed() >= Duration::from_millis(900), "no delay after a wrong code");
                failures += 1;
            }
            // Let the responder finish this request before the next one.
            thread::sleep(Duration::from_millis(300));
        }
        assert!(b.wait(5, |e| matches!(e, Event::PairingModeOff { .. })).is_some());
        a.collect(1);
        // (A's last request, still waiting for a code, is cancelled by the new one.)
        a.cmd(Command::Pair { id: None, addr: Some(b.addr().to_string()) });
        let cancelled = Event::PairResult { ok: false, error: Some("cancelled".into()) };
        let r = a.wait(10, |e| matches!(e, Event::PairResult { .. } | Event::PairNeedsCode { .. }) && *e != cancelled);
        assert_eq!(r, Some(Event::PairResult { ok: false, error: Some("rejected".into()) }));
        // Turning pairing mode back on resets the count.
        b.cmd(Command::PairingMode { on: true });
        thread::sleep(Duration::from_millis(300));
        a.cmd(Command::Pair { id: None, addr: Some(b.addr().to_string()) });
        assert!(a.wait(10, |e| matches!(e, Event::PairNeedsCode { .. })).is_some());
    }

    #[test]
    fn layout_mirrors() {
        let (a, b) = paired_nodes();
        a.cmd(Command::SetEdge { edge: Edge::Bottom });
        assert_eq!(
            b.wait(5, |e| matches!(e, Event::LayoutChanged { .. })),
            Some(Event::LayoutChanged { edge: Edge::Top })
        );
        assert_eq!(b.peer().unwrap().edge, Edge::Top);
        assert_eq!(b.saved_peer().unwrap().edge, Edge::Top);
        assert_eq!(a.peer().unwrap().edge, Edge::Bottom);
        assert_eq!(a.saved_peer().unwrap().edge, Edge::Bottom);
        assert_eq!(b.engine.edges.lock().unwrap().last(), Some(&Edge::Top));
        assert_eq!(a.engine.edges.lock().unwrap().last(), Some(&Edge::Bottom));
    }

    #[test]
    fn unpair_both_sides() {
        let (a, b) = paired_nodes();
        a.cmd(Command::Unpair);
        for n in [&a, &b] {
            assert!(n.wait(5, |e| *e == Event::Unpaired).is_some());
            assert_eq!(n.peer(), None);
            assert_eq!(n.saved_peer(), None);
        }
        thread::sleep(Duration::from_secs(3)); // nobody redials
        for n in [&a, &b] {
            assert_eq!(n.engine.connected.load(Ordering::SeqCst), 1);
            assert_eq!(n.engine.disconnected.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn smaller_id_dials() {
        let (small, large) = ordered();
        let (to_small, to_large) = (
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap(),
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap(),
        );
        let _s = start(small.clone(), Some(record(&large, Some(to_large.local_addr().unwrap()), Edge::Left)));
        let _l = start(large.clone(), Some(record(&small, Some(to_small.local_addr().unwrap()), Edge::Right)));
        let accepts = |l: TcpListener, secs: u64| {
            l.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + Duration::from_secs(secs);
            while Instant::now() < deadline {
                if l.accept().is_ok() {
                    return true;
                }
                thread::sleep(Duration::from_millis(50));
            }
            false
        };
        let t = thread::spawn(move || accepts(to_small, 5));
        assert!(accepts(to_large, 5), "smaller id did not dial");
        assert!(!t.join().unwrap(), "larger id dialed");
    }

    /// Obligation: a replayed Noise KK message 1 must not produce Connected.
    #[test]
    fn replayed_kk_message_does_not_connect() {
        let (small, large) = ordered();
        let b = start(large.clone(), Some(record(&small, None, Edge::Left)));
        b.collect(1);
        // Record a genuine first handshake message from `small` (the attacker saw it on the LAN).
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = l.local_addr().unwrap();
        let (s2, lpub) = (small.clone(), large.public_key);
        thread::spawn(move || {
            let mut s = TcpStream::connect(addr).unwrap();
            let _ = crate::secure::handshake(&mut s, &s2, &lpub, true);
        });
        let (mut rec, _) = l.accept().unwrap();
        let mut len = [0u8; 2];
        rec.read_exact(&mut len).unwrap();
        let mut msg1 = vec![0u8; u16::from_be_bytes(len) as usize];
        rec.read_exact(&mut msg1).unwrap();
        drop(rec);

        // Replay it to B under small's identity.
        let mut s = TcpStream::connect(b.addr()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let hello = Msg::Hello {
            version: VERSION,
            device_id: small.device_id.clone(),
            name: "x".into(),
            os: Os::current(),
            udp_port: 1,
            intent: Intent::Resume,
        };
        write_msg(&mut s, &hello).unwrap();
        assert!(matches!(read_msg(&mut s).unwrap(), Msg::Hello { .. }));
        assert_eq!(read_msg(&mut s).unwrap(), Msg::Accepted);
        s.write_all(&len).unwrap();
        s.write_all(&msg1).unwrap();
        let mut reply = [0u8; 2];
        s.read_exact(&mut reply).unwrap(); // B answered message 2 ...
        thread::sleep(Duration::from_millis(500));
        drop(s); // ... but the attacker cannot send a valid transport message.
        let evs = b.collect(2);
        assert!(!evs.iter().any(connected), "{evs:?}");
        assert!(!evs.iter().any(|e| matches!(e, Event::TrustBroken { .. })), "{evs:?}");
        assert_eq!(b.engine.connected.load(Ordering::SeqCst), 0);
    }

    /// N1: a requester that gets the responder's sealed message (enough to test one guess
    /// offline) and then hangs up still uses up an attempt and waits out the delay.
    #[test]
    fn hangup_after_spake_counts_as_failure() {
        use spake2::{Ed25519Group, Identity as SpakeIdentity, Password, Spake2};
        let b = start(ident(), None);
        b.cmd(Command::PairingMode { on: true });
        thread::sleep(Duration::from_millis(200));
        for i in 0..10 {
            let mut s = TcpStream::connect(b.addr()).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let hello = Msg::Hello {
                version: VERSION,
                device_id: "00000000000000ee".into(),
                name: "x".into(),
                os: Os::Windows,
                udp_port: 1,
                intent: Intent::Pair,
            };
            write_msg(&mut s, &hello).unwrap();
            assert!(matches!(read_msg(&mut s).unwrap(), Msg::Hello { .. }));
            assert_eq!(read_msg(&mut s).unwrap(), Msg::Accepted, "connection {i}");
            let (_, out) = Spake2::<Ed25519Group>::start_symmetric(
                &Password::new(b"123456"),
                &SpakeIdentity::new(b"lkvm-pair-v6"),
            );
            write_msg(&mut s, &Msg::PairSpake { msg: out }).unwrap();
            assert!(matches!(read_msg(&mut s).unwrap(), Msg::PairSpake { .. }));
            assert!(matches!(read_msg(&mut s).unwrap(), Msg::PairSealed { .. }));
            drop(s); // test the guess offline, never answer
                     // Wait until the responder is done with this request.
            assert!(b.wait(5, |e| matches!(e, Event::PairResult { .. })).is_some(), "connection {i}");
        }
        assert!(b.wait(5, |e| matches!(e, Event::PairingModeOff { .. })).is_some());
        assert_eq!(b.peer(), None);
    }

    /// Important 1: an edge changed while not connected reaches the peer when the next
    /// session goes live (here on the listener side, which never dials).
    #[test]
    fn layout_change_while_offline_syncs_on_connect() {
        let (small, large) = ordered();
        let b = start(large.clone(), Some(record(&small, None, Edge::Left)));
        b.cmd(Command::SetEdge { edge: Edge::Top });
        assert!(
            b.until(10, || b.try_saved_peer().is_some_and(|p| p.layout_dirty)),
            "the pending sync must survive a restart"
        );
        assert!(b.peer().unwrap().layout_dirty);
        let a = start(small.clone(), Some(record(&large, Some(b.addr()), Edge::Right)));
        assert_eq!(
            a.wait(10, |e| matches!(e, Event::LayoutChanged { .. })),
            Some(Event::LayoutChanged { edge: Edge::Bottom })
        );
        assert_eq!(a.peer().unwrap().edge, Edge::Bottom);
        assert!(
            b.until(10, || {
                b.peer().is_some_and(|p| p.edge == Edge::Top && !p.layout_dirty)
                    && b.try_saved_peer().is_some_and(|p| !p.layout_dirty)
                    && a.peer().is_some_and(|p| !p.layout_dirty)
            }),
            "the peer's LayoutAck clears the flag: b {:?}, a {:?}",
            b.peer(),
            a.peer()
        );
        assert_eq!(b.peer().unwrap().edge, Edge::Top);

        // Both sides changed it offline: one deterministic winner (the smaller id), no swap.
        a.settings.lock().unwrap().peer.as_mut().unwrap().last_addr = Some("127.0.0.1:9".parse().unwrap());
        b.cmd(Command::Unpair); // ends the session; re-seed both records as dirty
        thread::sleep(Duration::from_millis(800));
        let (a2, b2) = (record(&b.id, Some(b.addr()), Edge::Left), record(&a.id, None, Edge::Bottom));
        let a2 = PeerRecord { layout_dirty: true, ..a2 };
        let b2 = PeerRecord { layout_dirty: true, ..b2 };
        drop((a, b));
        let b = start(large, Some(b2));
        let a = start(small, Some(PeerRecord { last_addr: Some(b.addr()), ..a2 }));
        assert!(a.wait(10, connected).is_some());
        assert!(
            a.until(10, || a.peer().is_some_and(|p| !p.layout_dirty) && b.peer().is_some_and(|p| !p.layout_dirty)),
            "both records settle: a {:?}, b {:?}",
            a.peer(),
            b.peer()
        );
        let (ea, eb) = (a.peer().unwrap(), b.peer().unwrap());
        assert_eq!(ea.edge, Edge::Left, "the smaller id keeps its edge");
        assert_eq!(eb.edge, Edge::Right);
        assert!(!ea.layout_dirty && !eb.layout_dirty);
    }

    /// Important 1: re-pairing with a device one side still remembers leaves both edges
    /// mirrored (the initiator's edge wins).
    #[test]
    fn repair_keeps_layouts_consistent() {
        for initiator_remembers in [true, false] {
            let (ia, ib) = (ident(), ident());
            let (ra, rb) = if initiator_remembers {
                (Some(record(&ib, None, Edge::Top)), None)
            } else {
                (None, Some(record(&ia, None, Edge::Top)))
            };
            let (a, b) = (start(ia, ra), start(ib, rb));
            b.cmd(Command::PairingMode { on: true });
            a.cmd(Command::Pair { id: None, addr: Some(b.addr().to_string()) });
            assert!(a.wait(10, |e| matches!(e, Event::PairNeedsCode { .. })).is_some());
            let code = pair_code(&b);
            a.cmd(Command::EnterCode { code });
            assert!(a.wait(10, connected).is_some());
            assert!(b.wait(10, connected).is_some());
            assert!(
                a.until(10, || {
                    let (pa, pb) = (a.peer(), b.peer());
                    pa.zip(pb)
                        .is_some_and(|(pa, pb)| pa.edge == pb.edge.opposite() && !pa.layout_dirty && !pb.layout_dirty)
                        && a.try_saved_peer()
                            .zip(b.try_saved_peer())
                            .is_some_and(|(sa, sb)| sa.edge == sb.edge.opposite())
                }),
                "initiator_remembers={initiator_remembers}: {:?} vs {:?}",
                a.peer(),
                b.peer()
            );
            let (pa, pb) = (a.peer().unwrap(), b.peer().unwrap());
            assert_eq!(pa.edge, pb.edge.opposite(), "initiator_remembers={initiator_remembers}: {pa:?} vs {pb:?}");
            assert_eq!(a.saved_peer().unwrap().edge, b.saved_peer().unwrap().edge.opposite());
            assert!(!pa.layout_dirty && !pb.layout_dirty);
        }
    }

    /// M5: turning pairing mode off cancels a pairing that is waiting for the code, and
    /// frees the slot for the next one.
    #[test]
    fn pairing_mode_off_cancels_responder() {
        let (a, b) = (start(ident(), None), start(ident(), None));
        b.cmd(Command::PairingMode { on: true });
        a.cmd(Command::Pair { id: None, addr: Some(b.addr().to_string()) });
        assert!(a.wait(10, |e| matches!(e, Event::PairNeedsCode { .. })).is_some());
        let code = pair_code(&b);
        b.cmd(Command::PairingMode { on: false });
        thread::sleep(Duration::from_millis(300));
        a.cmd(Command::EnterCode { code });
        let evs = a.collect(3);
        assert!(!evs.iter().any(|e| matches!(e, Event::Paired { .. })), "{evs:?}");
        assert_eq!(b.peer(), None);
        b.cmd(Command::PairingMode { on: true });
        thread::sleep(Duration::from_millis(300));
        a.cmd(Command::Pair { id: None, addr: Some(b.addr().to_string()) });
        assert!(a.wait(10, |e| matches!(e, Event::PairNeedsCode { .. })).is_some());
        let code = pair_code(&b);
        a.cmd(Command::EnterCode { code });
        assert!(a.wait(10, |e| matches!(e, Event::Paired { .. })).is_some());
    }

    /// I-1: the responder leaving the code screen reaches the requester at once, not after CODE_WAIT.
    #[test]
    fn responder_cancel_reaches_requester_quickly() {
        let (a, b) = (start(ident(), None), start(ident(), None));
        b.cmd(Command::PairingMode { on: true });
        a.cmd(Command::Pair { id: None, addr: Some(b.addr().to_string()) });
        assert!(a.wait(10, |e| matches!(e, Event::PairNeedsCode { .. })).is_some());
        let _ = pair_code(&b);
        let t = Instant::now();
        b.cmd(Command::PairingMode { on: false });
        let r = a.wait(3, |e| matches!(e, Event::PairResult { .. }));
        assert_eq!(r, Some(Event::PairResult { ok: false, error: Some("cancelled".into()) }));
        assert!(t.elapsed() < Duration::from_secs(2), "took {:?}", t.elapsed());
    }

    /// M-6: the requester cancelling before it sent a code shows "cancelled" on the responder.
    #[test]
    fn requester_cancel_reports_cancelled_on_responder() {
        let (a, b) = (start(ident(), None), start(ident(), None));
        b.cmd(Command::PairingMode { on: true });
        a.cmd(Command::Pair { id: None, addr: Some(b.addr().to_string()) });
        assert!(a.wait(10, |e| matches!(e, Event::PairNeedsCode { .. })).is_some());
        let _ = pair_code(&b);
        a.cmd(Command::CancelPair);
        let r = b.wait(5, |e| matches!(e, Event::PairResult { .. }));
        assert_eq!(r, Some(Event::PairResult { ok: false, error: Some("cancelled".into()) }));
    }

    /// M1: an over-long device name is clamped before it goes on the wire (a Hello over
    /// MAX_HELLO would be refused).
    #[test]
    fn long_device_name_still_pairs() {
        let a = start(ident(), None);
        let id = ident();
        let b = start_with(id, None, "가".repeat(2000));
        b.cmd(Command::PairingMode { on: true });
        a.cmd(Command::Pair { id: None, addr: Some(b.addr().to_string()) });
        match a.wait(10, |e| matches!(e, Event::PairNeedsCode { .. } | Event::PairResult { .. })) {
            Some(Event::PairNeedsCode { peer_name }) => assert_eq!(peer_name.chars().count(), 64),
            other => panic!("{other:?}"),
        }
        let code = pair_code(&b);
        a.cmd(Command::EnterCode { code });
        assert!(a.wait(10, |e| matches!(e, Event::Paired { .. })).is_some());
        assert_eq!(a.peer().unwrap().name.chars().count(), 64);
    }

    #[test]
    fn device_id_must_match_key() {
        let i = ident();
        assert!(id_matches_key(&i.device_id, &i.public_key));
        assert!(!id_matches_key("0000000000000000", &i.public_key));
    }

    /// Obligation: a v5 peer fails cleanly at Hello (no panic, the core keeps working).
    #[test]
    fn v5_hello_refused() {
        let b = start(ident(), None);
        let mut s = TcpStream::connect(b.addr()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        // v5 Hello { version: 5, session: 7, udp_port: 24801, os: MacOS }, postcard + u32 BE length.
        let body = [0u8, 5, 7, 0xC1, 0xC1, 0x01, 1];
        s.write_all(&(body.len() as u32).to_be_bytes()).unwrap();
        s.write_all(&body).unwrap();
        assert!(matches!(read_msg(&mut s).unwrap(), Msg::Hello { version: VERSION, .. }));
        assert!(read_msg(&mut s).is_err(), "connection must close");
        assert_eq!(
            read_hello(&mut std::io::Cursor::new([&(body.len() as u32).to_be_bytes()[..], &body].concat()))
                .unwrap_err()
                .to_string(),
            format!("peer runs an older version (protocol v5, this build v{VERSION}); update it")
        );
        // Still serving: a pairing request is answered.
        let a = start(ident(), None);
        a.cmd(Command::Pair { id: None, addr: Some(b.addr().to_string()) });
        assert!(a.wait(10, |e| matches!(e, Event::PairResult { .. })).is_some());
    }
}

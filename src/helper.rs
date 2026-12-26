//! Sharing in another process: the helper (`run_helper`) runs a `LocalShare` for an engine
//! that reaches it through `RemoteShare`. `ShareCmd` goes one way and `WireOut` the other,
//! each as a `u32` little endian length and then postcard.

use crate::dragui::DragUi;
use crate::ipc::{BatchResult, Event, FileDir};
use crate::protocol::{Msg, MAX_FRAME};
use crate::share::{DragOut, Found, LocalShare, Share, ShareCmd, ShareOut};
use log::warn;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::mpsc::{self, SendError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

/// Room for a relayed `Msg` of `MAX_FRAME` bytes and what wraps it.
const MAX_HELPER_FRAME: usize = MAX_FRAME + 64;

/// `ShareOut` on the wire. The event is JSON: postcard cannot decode an internally tagged enum.
#[derive(Serialize, Deserialize, Debug)]
enum WireOut {
    ToPeer(u64, Msg),
    Event(String),
    Drag(DragOut),
}

fn invalid(e: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e)
}

/// Writes one frame; `InvalidData`, with nothing written, when `v` is too big for one.
pub fn write_frame<T: Serialize>(w: &mut impl Write, v: &T) -> io::Result<()> {
    let mut buf = postcard::to_extend(v, vec![0; 4]).map_err(invalid)?;
    let len = buf.len() - 4;
    if len > MAX_HELPER_FRAME {
        return Err(invalid(format!("frame of {len} bytes")));
    }
    buf[..4].copy_from_slice(&(len as u32).to_le_bytes());
    w.write_all(&buf)?;
    w.flush()
}

/// Reads one frame; `UnexpectedEof` when the other end is gone.
pub fn read_frame<T: DeserializeOwned>(r: &mut impl Read) -> io::Result<T> {
    let mut len = [0; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_HELPER_FRAME {
        return Err(invalid(format!("frame of {len} bytes")));
    }
    let mut buf = vec![0; len];
    r.read_exact(&mut buf)?;
    postcard::from_bytes(&buf).map_err(invalid)
}

/// Writes what comes on `frames` until the pipe or the channel is gone.
fn write_frames<T: Serialize>(frames: impl IntoIterator<Item = T>, mut w: impl Write) {
    for f in frames {
        match write_frame(&mut w, &f) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::InvalidData => warn!("helper pipe: message dropped: {e}"),
            Err(e) => return warn!("helper pipe: {e}"),
        }
    }
}

/// The helper process: does the sharing for the engine at the other end of `r` and `w`, until
/// `r` ends.
pub fn run_helper(
    r: impl Read + Send + 'static,
    w: impl Write + Send + 'static,
    clipboard_on: bool,
    ui: Arc<dyn DragUi>,
) -> io::Result<()> {
    serve(r, w, |out| LocalShare::new(clipboard_on, out, ui))
}

fn serve(
    mut r: impl Read,
    w: impl Write + Send + 'static,
    share: impl FnOnce(Sender<ShareOut>) -> LocalShare,
) -> io::Result<()> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new().name("helper-out".into()).spawn(move || {
        let frames = rx.into_iter().filter_map(|out| match out {
            ShareOut::ToPeer(link, m) => Some(WireOut::ToPeer(link, m)),
            ShareOut::Event(e) => serde_json::to_string(&e).ok().map(WireOut::Event),
            ShareOut::Drag(d) => Some(WireOut::Drag(d)),
        });
        write_frames(frames, w)
    })?;
    let share = share(tx);
    loop {
        match read_frame::<ShareCmd>(&mut r) {
            Ok(cmd) => share.send(cmd),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        }
    }
}

/// The engine's side of the helper. It works without one too: `attach` gives it one, and
/// again after it died.
pub struct RemoteShare {
    state: Arc<Mutex<State>>,
}

struct State {
    out: Sender<ShareOut>,
    /// Bumped whenever a helper is let go, so that its threads change nothing any more.
    conn: u64,
    /// The attached helper's writer thread.
    helper: Option<Sender<ShareCmd>>,
    /// The engine says these only when they change: replayed to every new helper.
    enabled: Option<bool>,
    side: Option<bool>,
    link: Option<Option<u64>>,
    /// The helper was given a drag to send and has not yet offered or cancelled it.
    dragging: bool,
    /// The helper was given a drag to show, and it is not over.
    showing: bool,
    /// Ids of the batches offered over the current link, either way, and not yet over.
    offered: BTreeSet<u32>,
    /// The batch under way, which has had no outcome yet.
    sending: Option<Open>,
    receiving: Option<Open>,
}

/// What the `Batch` of a batch cut off by the helper says.
struct Open {
    name: String,
    folder: bool,
    /// 0 until the first `File` event, which also gives the name.
    count: u32,
}

impl RemoteShare {
    pub fn new(out: Sender<ShareOut>) -> Arc<RemoteShare> {
        let state = State {
            out,
            conn: 0,
            helper: None,
            enabled: None,
            side: None,
            link: None,
            dragging: false,
            showing: false,
            offered: BTreeSet::new(),
            sending: None,
            receiving: None,
        };
        Arc::new(RemoteShare { state: Arc::new(Mutex::new(state)) })
    }

    /// Takes the helper that reads from `w` and writes to `r`, in place of any before it.
    pub fn attach(&self, mut r: impl Read + Send + 'static, w: impl Write + Send + 'static) {
        let (tx, rx) = mpsc::channel();
        let conn = {
            let mut s = self.state.lock().unwrap();
            s.lost();
            let replay = [s.enabled.map(ShareCmd::Enabled), s.side.map(ShareCmd::Side), s.link.map(ShareCmd::Link)];
            for cmd in replay.into_iter().flatten() {
                let _ = tx.send(cmd);
            }
            s.helper = Some(tx);
            s.conn
        };
        let (state, written) = (self.state.clone(), self.state.clone());
        let writer = move || {
            write_frames(rx, w);
            // A failed write: a pipe need not end the reader for it.
            written.lock().unwrap().lost_if(conn);
        };
        let spawned = thread::Builder::new().name("helper-write".into()).spawn(writer).and_then(|_| {
            thread::Builder::new().name("helper-read".into()).spawn(move || loop {
                let frame = read_frame::<WireOut>(&mut r);
                let mut s = state.lock().unwrap();
                if s.conn != conn {
                    return;
                }
                match frame {
                    Ok(f) => s.on_frame(f),
                    Err(e) => {
                        warn!("clipboard and file helper gone: {e}");
                        return s.lost();
                    }
                }
            })
        });
        if let Err(e) = spawned {
            warn!("clipboard and file sharing disabled: {e}");
            self.state.lock().unwrap().lost();
        }
    }
}

impl Share for RemoteShare {
    fn send(&self, cmd: ShareCmd) {
        let mut s = self.state.lock().unwrap();
        match &cmd {
            ShareCmd::Enabled(on) => s.enabled = Some(*on),
            ShareCmd::Side(first) => s.side = Some(*first),
            ShareCmd::Link(link) => {
                if s.link.flatten() != *link {
                    s.offered.clear();
                    s.dragging = false;
                }
                s.link = Some(*link);
            }
            ShareCmd::Peer(m) if s.helper.is_some() => s.track(m),
            _ => {}
        }
        // Noted only once the helper has it: what it never got is answered below instead.
        let sent = match &cmd {
            ShareCmd::SendFiles { paths, folder, .. } => {
                Some(Open { name: file_name(paths), folder: *folder, count: 0 })
            }
            _ => None,
        };
        let drag = matches!(cmd, ShareCmd::DragSend { .. }) && s.link.flatten().is_some();
        let showing = match &cmd {
            ShareCmd::DragShow { .. } => true,
            ShareCmd::DragDiscard { .. } => false,
            _ => s.showing,
        };
        let cmd = match &s.helper {
            Some(helper) => match helper.send(cmd) {
                Ok(()) => {
                    s.showing = showing;
                    if let Some(open) = sent {
                        s.sending.get_or_insert(open);
                    }
                    s.dragging |= drag;
                    return;
                }
                Err(SendError(cmd)) => cmd,
            },
            None => cmd,
        };
        match cmd {
            ShareCmd::SendFiles { paths, folder, .. } => {
                s.not_connected(FileDir::Send, Open { name: file_name(&paths), folder, count: 0 })
            }
            ShareCmd::Peer(m) => s.refuse(&m),
            ShareCmd::DragProbe(number) => s.drag(DragOut::Probed(number, Found::Nothing)),
            ShareCmd::DragShow { .. } => s.drag(DragOut::Files { ok: false }),
            // The peer has the `DragStart`: its files will not come.
            ShareCmd::DragSend { .. } => {
                if let Some(link) = s.link.flatten() {
                    let _ = s.out.send(ShareOut::ToPeer(link, Msg::DragCancel));
                }
            }
            _ => {}
        }
    }
}

fn file_name(paths: &[String]) -> String {
    let name = paths.first().and_then(|p| Path::new(p).file_name());
    name.map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

impl State {
    fn not_connected(&self, dir: FileDir, open: Open) {
        let Open { name, folder, count } = open;
        let result = BatchResult::Failed { reason: "not_connected".into() };
        let event = Event::Batch { dir, name, folder, count, ok: 0, failed: 0, result, clip: false, drag: false };
        let _ = self.out.send(ShareOut::Event(event));
    }

    fn drag(&self, what: DragOut) {
        let _ = self.out.send(ShareOut::Drag(what));
    }

    /// Answers for the helper what would leave the peer waiting.
    fn refuse(&mut self, m: &Msg) {
        let Some(link) = self.link.flatten() else { return };
        let answer = match *m {
            Msg::FilesOffer { batch, .. } => {
                Msg::FilesReply { batch, accept: false, reason: Some("not_connected".into()) }
            }
            Msg::BlobStart { id, .. } => Msg::BlobCancel { id },
            _ => return,
        };
        // A refused offer is over.
        self.track(&answer);
        let _ = self.out.send(ShareOut::ToPeer(link, answer));
    }

    /// Follows which batches are offered and not over.
    fn track(&mut self, m: &Msg) {
        match m {
            Msg::FilesOffer { batch, .. } => {
                self.offered.insert(*batch);
            }
            Msg::FilesDone { batch, .. }
            | Msg::FilesCancel { batch, .. }
            | Msg::FilesReply { batch, accept: false, .. } => {
                self.offered.remove(batch);
            }
            _ => {}
        }
    }

    fn on_frame(&mut self, frame: WireOut) {
        let out = match frame {
            WireOut::Drag(d) => {
                if matches!(d, DragOut::Ended { .. }) {
                    self.showing = false;
                }
                ShareOut::Drag(d)
            }
            WireOut::ToPeer(link, m) => {
                if self.link.flatten() == Some(link) {
                    if matches!(m, Msg::FilesOffer { drag: true, .. } | Msg::DragCancel) {
                        self.dragging = false;
                    }
                    self.track(&m);
                }
                ShareOut::ToPeer(link, m)
            }
            WireOut::Event(json) => match serde_json::from_str::<Event>(&json) {
                Ok(event) => {
                    self.watch(&event);
                    ShareOut::Event(event)
                }
                Err(e) => return warn!("helper: unreadable event: {e}"),
            },
        };
        let _ = self.out.send(out);
    }

    /// Follows which batches the GUI shows as running.
    fn watch(&mut self, event: &Event) {
        match event {
            Event::File { dir, name, count, .. } => {
                let unnamed = || Open { name: String::new(), folder: false, count: 0 };
                let open = self.open(*dir).get_or_insert_with(unnamed);
                if open.count == 0 {
                    (open.name, open.count) = (name.clone(), *count);
                }
            }
            // "busy" refuses another batch: the running one goes on.
            Event::Batch { result: BatchResult::Failed { reason }, .. } if reason == "busy" => {}
            Event::Batch { dir, .. } => *self.open(*dir) = None,
            _ => {}
        }
    }

    fn open(&mut self, dir: FileDir) -> &mut Option<Open> {
        match dir {
            FileDir::Send => &mut self.sending,
            FileDir::Recv => &mut self.receiving,
        }
    }

    /// `lost`, unless helper `conn` was let go already.
    fn lost_if(&mut self, conn: u64) {
        if self.conn == conn {
            self.lost();
        }
    }

    /// The helper is gone: what it had in progress ends here, for the GUI and the peer.
    fn lost(&mut self) {
        self.conn += 1;
        self.helper = None;
        // Its window went with it: whether or not the files are there, nothing can be dropped.
        if std::mem::take(&mut self.showing) {
            self.drag(DragOut::Files { ok: false });
        }
        let offered = std::mem::take(&mut self.offered);
        let dragging = std::mem::take(&mut self.dragging);
        if let Some(link) = self.link.flatten() {
            // The peer has the `DragStart` and no offer: nothing else would end its wait.
            if dragging {
                let _ = self.out.send(ShareOut::ToPeer(link, Msg::DragCancel));
            }
            for batch in offered {
                let cancel = Msg::FilesCancel { batch, reason: Some("not_connected".into()) };
                let _ = self.out.send(ShareOut::ToPeer(link, cancel));
            }
        }
        for dir in [FileDir::Send, FileDir::Recv] {
            if let Some(open) = self.open(dir).take() {
                self.not_connected(dir, open);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dragui::fake::FakeUi;
    use crate::dragui::NoUi;
    use crate::ipc::FileState;
    use crate::protocol::{BlobKind, DragItem};
    use crate::share::Dragged;
    use std::io::PipeReader;
    use std::io::PipeWriter;
    use std::sync::mpsc::Receiver;
    use std::time::Duration;

    /// The helper's end of the two pipes a `RemoteShare` was attached to.
    fn attach(remote: &RemoteShare) -> (PipeReader, PipeWriter) {
        let (cmd_r, cmd_w) = std::io::pipe().unwrap();
        let (out_r, out_w) = std::io::pipe().unwrap();
        remote.attach(out_r, cmd_w);
        (cmd_r, out_w)
    }

    fn remote() -> (Arc<RemoteShare>, Receiver<ShareOut>) {
        let (tx, rx) = mpsc::channel();
        (RemoteShare::new(tx), rx)
    }

    fn next(rx: &Receiver<ShareOut>) -> ShareOut {
        rx.recv_timeout(Duration::from_secs(5)).unwrap()
    }

    fn cmd(r: &mut impl Read) -> ShareCmd {
        read_frame(r).unwrap()
    }

    fn event(w: &mut impl Write, e: &Event) {
        write_frame(w, &WireOut::Event(serde_json::to_string(e).unwrap())).unwrap();
    }

    fn progress(dir: FileDir, name: &str) -> Event {
        let state = FileState::Progress { done: 1, total: 2 };
        Event::File { dir, name: name.into(), state, index: 1, count: 3 }
    }

    fn batch(dir: FileDir, name: &str, count: u32, reason: &str) -> Event {
        let result = BatchResult::Failed { reason: reason.into() };
        let drag = false;
        Event::Batch { dir, name: name.into(), folder: false, count, ok: 0, failed: 0, result, clip: false, drag }
    }

    fn offer(batch: u32) -> Msg {
        Msg::FilesOffer { batch, root: None, count: 3, total: 6, empty_dirs: vec![], clip: false, drag: false }
    }

    fn cancelled(batch: u32) -> Msg {
        Msg::FilesCancel { batch, reason: Some("not_connected".into()) }
    }

    #[test]
    fn frame_round_trip_and_oversize() {
        let sent = ShareCmd::Peer(Msg::Key { vk: 65, down: true });
        let mut buf = Vec::new();
        write_frame(&mut buf, &sent).unwrap();
        assert_eq!(u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize, buf.len() - 4);
        assert_eq!(cmd(&mut buf.as_slice()), sent);

        let long = ((MAX_FRAME + 65) as u32).to_le_bytes();
        let err = read_frame::<ShareCmd>(&mut long.as_slice()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let err = write_frame(&mut Vec::new(), &vec![0u8; MAX_FRAME + 65]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn remote_without_helper_fails_send() {
        let (s, rx) = remote();
        s.send(ShareCmd::SendFiles { paths: vec!["/a/photo.png".into()], folder: false, paused: false });
        assert_eq!(next(&rx), ShareOut::Event(batch(FileDir::Send, "photo.png", 0, "not_connected")));
    }

    #[test]
    fn attach_replays_state() {
        let (s, _rx) = remote();
        s.send(ShareCmd::Enabled(false));
        s.send(ShareCmd::Side(true));
        s.send(ShareCmd::Link(Some(1)));
        s.send(ShareCmd::Push); // dropped: no helper
        let (mut r, _w) = attach(&s);
        s.send(ShareCmd::Reset);
        assert_eq!(cmd(&mut r), ShareCmd::Enabled(false));
        assert_eq!(cmd(&mut r), ShareCmd::Side(true));
        assert_eq!(cmd(&mut r), ShareCmd::Link(Some(1)));
        assert_eq!(cmd(&mut r), ShareCmd::Reset);
    }

    #[test]
    fn helper_death_fails_open_batch() {
        let (s, rx) = remote();
        s.send(ShareCmd::Link(Some(4)));
        let (r, mut w) = attach(&s);
        s.send(ShareCmd::Peer(offer(9)));
        event(&mut w, &progress(FileDir::Recv, "a.txt"));
        assert_eq!(next(&rx), ShareOut::Event(progress(FileDir::Recv, "a.txt")));
        drop((r, w));
        let got = [next(&rx), next(&rx)];
        assert!(got.contains(&ShareOut::Event(batch(FileDir::Recv, "a.txt", 3, "not_connected"))), "{got:?}");
        assert!(got.contains(&ShareOut::ToPeer(4, cancelled(9))), "{got:?}");
        // And it is gone: sending now fails as before there was a helper.
        s.send(ShareCmd::SendFiles { paths: vec!["b".into()], folder: false, paused: false });
        assert_eq!(next(&rx), ShareOut::Event(batch(FileDir::Send, "b", 0, "not_connected")));
    }

    #[test]
    fn only_what_is_still_open_fails_with_the_helper() {
        let (s, rx) = remote();
        s.send(ShareCmd::Link(Some(2)));
        let (r, mut w) = attach(&s);
        // Finished, refused and cancelled batches, and one of an earlier link.
        for b in [1, 2, 3] {
            s.send(ShareCmd::Peer(offer(b)));
        }
        s.send(ShareCmd::Peer(Msg::FilesDone { batch: 1, sent: 3, failed: 0 }));
        write_frame(&mut w, &WireOut::ToPeer(2, Msg::FilesReply { batch: 2, accept: false, reason: None })).unwrap();
        write_frame(&mut w, &WireOut::ToPeer(2, Msg::FilesCancel { batch: 3, reason: None })).unwrap();
        write_frame(&mut w, &WireOut::ToPeer(1, offer(4))).unwrap();
        // A batch still being sent; a second one refused as busy does not close it.
        write_frame(&mut w, &WireOut::ToPeer(2, offer(5))).unwrap();
        event(&mut w, &progress(FileDir::Send, "s"));
        event(&mut w, &batch(FileDir::Send, "other", 0, "busy"));
        // A received one that ended.
        event(&mut w, &progress(FileDir::Recv, "r"));
        event(&mut w, &batch(FileDir::Recv, "r", 3, "timeout"));
        for _ in 0..8 {
            next(&rx);
        }
        drop((r, w));
        let got = [next(&rx), next(&rx)];
        assert!(got.contains(&ShareOut::Event(batch(FileDir::Send, "s", 3, "not_connected"))), "{got:?}");
        assert!(got.contains(&ShareOut::ToPeer(2, cancelled(5))), "{got:?}");
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    }

    #[test]
    fn a_new_helper_replaces_the_old_one() {
        let (s, rx) = remote();
        let (mut old_r, mut old_w) = attach(&s);
        event(&mut old_w, &progress(FileDir::Send, "s"));
        next(&rx);
        let (mut r, _w) = attach(&s);
        assert_eq!(next(&rx), ShareOut::Event(batch(FileDir::Send, "s", 3, "not_connected")));
        // The old helper sees the end of its commands; its own end going changes nothing.
        assert_eq!(read_frame::<ShareCmd>(&mut old_r).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        drop(old_w);
        s.send(ShareCmd::Reset);
        assert_eq!(cmd(&mut r), ShareCmd::Reset);
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    }

    #[test]
    fn without_a_helper_what_the_peer_starts_is_refused() {
        let (s, rx) = remote();
        s.send(ShareCmd::Peer(offer(1))); // no link: nobody to answer
        s.send(ShareCmd::Link(Some(3)));
        s.send(ShareCmd::Peer(offer(9)));
        let reason = Some("not_connected".into());
        assert_eq!(next(&rx), ShareOut::ToPeer(3, Msg::FilesReply { batch: 9, accept: false, reason }));
        s.send(ShareCmd::Peer(Msg::BlobStart { id: 7, kind: BlobKind::ClipboardImage, len: 10 }));
        assert_eq!(next(&rx), ShareOut::ToPeer(3, Msg::BlobCancel { id: 7 }));
    }

    fn send_folder(s: &RemoteShare) {
        s.send(ShareCmd::SendFiles { paths: vec!["/a/dir".into()], folder: true, paused: false });
    }

    /// The `Batch` a folder send ends with when the helper goes.
    fn folder_lost(name: &str, count: u32) -> ShareOut {
        let mut e = batch(FileDir::Send, name, count, "not_connected");
        if let Event::Batch { folder, .. } = &mut e {
            *folder = true;
        }
        ShareOut::Event(e)
    }

    #[test]
    fn helper_death_during_the_scan_fails_the_send() {
        let (s, rx) = remote();
        let (r, w) = attach(&s);
        send_folder(&s);
        drop((r, w));
        assert_eq!(next(&rx), folder_lost("dir", 0));
    }

    #[test]
    fn a_send_handed_to_the_helper_is_open_until_its_batch() {
        let (s, rx) = remote();
        let (r, mut w) = attach(&s);
        // The first progress names it; a second send refused as busy does not close it.
        send_folder(&s);
        event(&mut w, &progress(FileDir::Send, "a.txt"));
        event(&mut w, &batch(FileDir::Send, "other", 0, "busy"));
        next(&rx);
        next(&rx);
        drop((r, w));
        assert_eq!(next(&rx), folder_lost("a.txt", 3));
        // One that ended before any progress is not failed again.
        let (r, mut w) = attach(&s);
        send_folder(&s);
        event(&mut w, &batch(FileDir::Send, "dir", 0, "unreadable"));
        next(&rx);
        drop((r, w));
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    }

    #[test]
    fn a_failed_write_detaches_the_helper() {
        let (s, rx) = remote();
        let (r, mut w) = attach(&s);
        event(&mut w, &progress(FileDir::Send, "s"));
        next(&rx);
        // Its input is gone, but its output does not end.
        drop(r);
        // A process that another test is spawning may hold the read end a moment longer, and a
        // write then succeeds: send until one fails.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let failed = loop {
            s.send(ShareCmd::Reset);
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(out) => break out,
                Err(e) => assert!(std::time::Instant::now() < deadline, "{e}"),
            }
        };
        assert_eq!(failed, ShareOut::Event(batch(FileDir::Send, "s", 3, "not_connected")));
        // What the detached helper still says is not listened to.
        let _ = write_frame(&mut w, &WireOut::ToPeer(1, offer(1)));
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    }

    /// `serve` over pipes, with a `LocalShare` whose folders are temporary ones.
    fn helper(name: &str, r: PipeReader, w: PipeWriter) -> thread::JoinHandle<io::Result<()>> {
        helper_with(name, r, w, Arc::new(NoUi))
    }

    fn helper_with(
        name: &str,
        r: PipeReader,
        w: PipeWriter,
        ui: Arc<dyn DragUi>,
    ) -> thread::JoinHandle<io::Result<()>> {
        let dir = crate::xfile::test_dir(&format!("{name}-download"));
        let clip_dir = crate::xfile::test_dir(&format!("{name}-clip"));
        thread::spawn(move || serve(r, w, |out| LocalShare::new_with_dirs(false, out, dir, clip_dir, ui)))
    }

    #[test]
    fn event_survives_the_wire() {
        let (s, rx) = remote();
        let (r, w) = attach(&s);
        helper("helper-event", r, w);
        s.send(ShareCmd::Link(Some(5)));
        s.send(ShareCmd::SendFiles { paths: vec!["/a/nope".into()], folder: false, paused: true });
        assert_eq!(next(&rx), ShareOut::Event(batch(FileDir::Send, "nope", 0, "paused")));
        // What is for the other machine comes back with the number of the link.
        s.send(ShareCmd::Peer(Msg::BlobStart { id: 1, kind: BlobKind::ClipboardImage, len: 10 }));
        assert_eq!(next(&rx), ShareOut::ToPeer(5, Msg::BlobCancel { id: 1 }));
    }

    #[test]
    fn without_a_helper_a_probe_finds_nothing() {
        let (s, rx) = remote();
        s.send(ShareCmd::DragProbe(4));
        assert_eq!(next(&rx), ShareOut::Drag(DragOut::Probed(4, Found::Nothing)));
        s.send(ShareCmd::DragShow { items: vec![] });
        assert_eq!(next(&rx), ShareOut::Drag(DragOut::Files { ok: false }));
        s.send(ShareCmd::Link(Some(3)));
        s.send(ShareCmd::DragSend { paths: vec!["/a".into()], paused: false });
        assert_eq!(next(&rx), ShareOut::ToPeer(3, Msg::DragCancel));
    }

    #[test]
    fn drag_replies_cross_the_helper_pipe() {
        let dragged = crate::xfile::test_dir("helper-drag-source");
        let ui = Arc::new(FakeUi { dragged: Some(vec![dragged.clone()]), ..FakeUi::default() });
        let (s, rx) = remote();
        let (r, w) = attach(&s);
        helper_with("helper-drag", r, w, ui);
        s.send(ShareCmd::DragProbe(7));
        let items = vec![DragItem { name: dragged.file_name().unwrap().to_str().unwrap().into(), dir: true }];
        let name = items[0].name.clone();
        let found = Dragged { paths: vec![dragged.to_str().unwrap().into()], items };
        assert_eq!(next(&rx), ShareOut::Drag(DragOut::Dragging(7, name)));
        assert_eq!(next(&rx), ShareOut::Drag(DragOut::Listed(7)));
        assert_eq!(next(&rx), ShareOut::Drag(DragOut::Probed(7, Found::Files(found))));
        // Nothing to stage.
        s.send(ShareCmd::DragShow { items: vec![] });
        assert_eq!(next(&rx), ShareOut::Drag(DragOut::Files { ok: false }));
    }

    fn drag_send() -> ShareCmd {
        ShareCmd::DragSend { paths: vec!["/a".into()], paused: false }
    }

    #[test]
    fn helper_death_before_the_drag_offer_cancels_the_drag() {
        let (s, rx) = remote();
        s.send(ShareCmd::Link(Some(4)));
        let (r, w) = attach(&s);
        s.send(drag_send());
        drop((r, w));
        assert_eq!(next(&rx), ShareOut::ToPeer(4, Msg::DragCancel));
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    }

    #[test]
    fn a_drag_answered_by_the_helper_is_not_cancelled_again() {
        let drag_offer =
            Msg::FilesOffer { batch: 1, root: None, count: 1, total: 1, empty_dirs: vec![], clip: false, drag: true };
        for answer in [drag_offer, Msg::DragCancel] {
            let (s, rx) = remote();
            s.send(ShareCmd::Link(Some(4)));
            let (r, mut w) = attach(&s);
            s.send(drag_send());
            write_frame(&mut w, &WireOut::ToPeer(4, answer.clone())).unwrap();
            next(&rx);
            drop((r, w));
            while let Ok(out) = rx.recv_timeout(Duration::from_millis(300)) {
                assert_ne!(out, ShareOut::ToPeer(4, Msg::DragCancel), "after {answer:?}");
            }
        }
        // Nor does the next link hear of the drag of the one before.
        let (s, rx) = remote();
        s.send(ShareCmd::Link(Some(4)));
        let (r, w) = attach(&s);
        s.send(drag_send());
        s.send(ShareCmd::Link(Some(5)));
        drop((r, w));
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    }

    #[test]
    fn helper_death_ends_the_drag_it_shows() {
        let lost = ShareOut::Drag(DragOut::Files { ok: false });
        let show = || ShareCmd::DragShow { items: vec![] };
        let (s, rx) = remote();
        let (r, mut w) = attach(&s);
        s.send(show());
        // Also with the files in place: the window is gone.
        write_frame(&mut w, &WireOut::Drag(DragOut::Files { ok: true })).unwrap();
        next(&rx);
        drop((r, w));
        assert_eq!(next(&rx), lost);
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "once");

        // Not for a drag that is over.
        let (r, w) = attach(&s);
        s.send(show());
        s.send(ShareCmd::DragDiscard { reason: "cancelled".into() });
        drop((r, w));
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        let (r, mut w) = attach(&s);
        s.send(show());
        let ended = DragOut::Ended { dropped: true };
        write_frame(&mut w, &WireOut::Drag(ended.clone())).unwrap();
        assert_eq!(next(&rx), ShareOut::Drag(ended));
        drop((r, w));
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    }

    #[test]
    fn helper_returns_at_end_of_input() {
        let (cmd_r, cmd_w) = std::io::pipe().unwrap();
        let (_out_r, out_w) = std::io::pipe().unwrap();
        let running = helper("helper-eof", cmd_r, out_w);
        drop(cmd_w);
        assert!(running.join().unwrap().is_ok());
    }
}

//! Clipboard and file sharing, behind `Share`: the engine (`peer`) only says what happened
//! (`ShareCmd`) and relays what comes back (`ShareOut`), so the sharing may run elsewhere
//! than the engine. `LocalShare` runs it in this process.

use crate::clipboard::ClipSync;
use crate::clipbundle::Bundle;
use crate::dragstage;
use crate::filexfer::{ClipHooks, FileSync};
use crate::ipc::Event;
use crate::protocol::{is_file_id, BlobKind, Msg};
use log::warn;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::SystemTime;

/// Engine -> sharing.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum ShareCmd {
    /// Clipboard sharing switched on or off.
    Enabled(bool),
    /// A link to the other machine came up (with its number, which `ShareOut::ToPeer` hands
    /// back), or is gone (`None`).
    Link(Option<u64>),
    /// Which side of the session this machine is (`SessionInfo::wins_ties`).
    Side(bool),
    /// New connection: the peer's clipboard is unknown again.
    Reset,
    /// Control is leaving this machine: send our clipboard.
    Push,
    /// A clipboard, `Blob*` or `Files*` message from the peer.
    Peer(Msg),
    /// Drop every transfer in progress: "not_connected", "paused" or "cancelled".
    Abort(String),
    /// The user sends files by hand (see `FileSync::send_files`).
    SendFiles { paths: Vec<String>, folder: bool, paused: bool },
    /// The user cancels the file batches in progress.
    CancelFiles,
}

/// Sharing -> engine. Across processes it travels as `helper::WireOut`.
#[derive(Clone, Debug, PartialEq)]
pub enum ShareOut {
    /// For the other machine, over the link of this number; dropped when that link is gone.
    ToPeer(u64, Msg),
    /// For the GUI.
    Event(Event),
}

pub trait Share: Send + Sync {
    /// Queues `cmd`. Never blocks (the input hook calls this).
    fn send(&self, cmd: ShareCmd);
}

/// The clipboard and file workers of this process.
pub struct LocalShare {
    clip: ClipSync,
    files: FileSync,
    out: Sender<ShareOut>,
    /// What the workers answer the current link on; `None` while there is none.
    link: Mutex<Option<Sender<Msg>>>,
    /// Bumped whenever the link changes, so that what is still queued for an old link is not
    /// sent over a new one.
    epoch: Arc<AtomicU64>,
}

impl LocalShare {
    pub fn new(clipboard_on: bool, out: Sender<ShareOut>) -> LocalShare {
        // Here and not where the engine starts: this is always the user's own process, never
        // the SYSTEM engine of the Windows service. In the background, as it may take a while.
        let cleaned = thread::Builder::new().name("drag-clean".into()).spawn(|| {
            dragstage::clean_old(&dragstage::base_dir(), SystemTime::now(), dragstage::KEEP);
        });
        if let Err(e) = cleaned {
            warn!("old dragged files are kept: {e}");
        }
        LocalShare::build(clipboard_on, out, FileSync::new)
    }

    /// Like `new`, with the download and clipboard staging folders somewhere else (tests).
    #[cfg(test)]
    pub(crate) fn new_with_dirs(
        clipboard_on: bool,
        out: Sender<ShareOut>,
        dir: PathBuf,
        clip_dir: PathBuf,
    ) -> LocalShare {
        LocalShare::build(clipboard_on, out, |events| FileSync::new_with_clip_dir(events, dir, clip_dir))
    }

    fn build(clipboard_on: bool, out: Sender<ShareOut>, files: impl FnOnce(Sender<Event>) -> FileSync) -> LocalShare {
        let (events, event_rx) = mpsc::channel();
        let event_out = out.clone();
        let spawned = thread::Builder::new().name("share-events".into()).spawn(move || {
            for ev in event_rx {
                if event_out.send(ShareOut::Event(ev)).is_err() {
                    return;
                }
            }
        });
        if let Err(e) = spawned {
            warn!("file transfer notices disabled: {e}");
        }
        let files = files(events);
        let clip = ClipSync::with_files(clipboard_on, files.clone());
        // The file worker and the clipboard worker reach each other through these.
        let (got, retry) = (clip.clone(), clip.clone());
        files.set_clip_hooks(ClipHooks {
            received: Arc::new(move |paths| got.apply_files(paths)),
            send_failed: Arc::new(move || retry.forget_files()),
        });
        LocalShare { clip, files, out, link: Mutex::new(None), epoch: Arc::new(AtomicU64::new(0)) }
    }

    fn link(&self) -> Option<Sender<Msg>> {
        self.link.lock().unwrap().clone()
    }

    fn set_link(&self, up: Option<u64>) {
        let mut link = self.link.lock().unwrap();
        let mine = self.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        *link = None;
        let Some(number) = up else { return };
        let (tx, rx) = mpsc::channel();
        let (out, epoch) = (self.out.clone(), self.epoch.clone());
        let spawned = thread::Builder::new().name("share-link".into()).spawn(move || {
            for m in rx {
                // Stopping drops `rx`: sending on this link then fails, as on a dead connection.
                if epoch.load(Ordering::SeqCst) != mine || out.send(ShareOut::ToPeer(number, m)).is_err() {
                    return;
                }
            }
        });
        match spawned {
            Ok(_) => *link = Some(tx),
            Err(e) => warn!("clipboard and file sharing disabled for this connection: {e}"),
        }
    }

    fn on_peer(&self, m: Msg) {
        match m {
            Msg::Clipboard { text } => self.clip.apply(text),
            Msg::ClipboardRich { items } => {
                if let Some(b) = Bundle::from_items(&items) {
                    self.clip.apply_rich(b);
                }
            }
            m => {
                let Some(link) = self.link() else { return };
                match route(&m) {
                    Route::File => self.files.blob_msg(m, link),
                    Route::Image => self.clip.blob_msg(m, link),
                }
            }
        }
    }
}

impl Share for LocalShare {
    fn send(&self, cmd: ShareCmd) {
        match cmd {
            ShareCmd::Enabled(on) => self.clip.set_enabled(on),
            ShareCmd::Link(up) => self.set_link(up),
            ShareCmd::Side(first) => self.files.set_side(first),
            ShareCmd::Reset => self.clip.reset(),
            ShareCmd::Push => {
                if let Some(link) = self.link() {
                    self.clip.push(&link);
                }
            }
            ShareCmd::Peer(m) => self.on_peer(m),
            ShareCmd::Abort(reason) => {
                self.clip.abort_transfers();
                self.files.abort(abort_reason(&reason));
            }
            ShareCmd::SendFiles { paths, folder, paused } => {
                let paths = paths.into_iter().map(PathBuf::from).collect();
                self.files.send_files(paths, folder, self.link(), paused);
            }
            ShareCmd::CancelFiles => self.files.cancel(),
        }
    }
}

/// The file worker's name for an `Abort` reason.
fn abort_reason(reason: &str) -> &'static str {
    match reason {
        "paused" => "paused",
        "cancelled" => "cancelled",
        _ => "not_connected",
    }
}

/// Which worker a `Blob*` message belongs to.
#[derive(Debug, PartialEq)]
enum Route {
    Image,
    File,
}

/// File transfers are told from clipboard images by their id (`protocol::FILE_ID_BIT`) and,
/// for the first message, by the kind they announce.
fn route(m: &Msg) -> Route {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::{BatchResult, Event};
    use crate::protocol::{BlobKind, Msg};
    use crate::xfile::test_dir;
    use std::sync::mpsc::{self, Receiver};
    use std::time::Duration;

    /// A `LocalShare` whose download and clipboard staging folders are temporary ones.
    fn share(name: &str, clipboard_on: bool) -> (LocalShare, Receiver<ShareOut>) {
        let (tx, rx) = mpsc::channel();
        let dir = test_dir(&format!("{name}-download"));
        let clip_dir = test_dir(&format!("{name}-clip"));
        (LocalShare::new_with_dirs(clipboard_on, tx, dir, clip_dir), rx)
    }

    #[test]
    fn send_without_link_reports_not_connected() {
        let (s, rx) = share("share-no-link", true);
        s.send(ShareCmd::SendFiles { paths: vec!["/nope".into()], folder: false, paused: false });
        let out = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(
            out,
            ShareOut::Event(Event::Batch { result: BatchResult::Failed { reason }, .. }) if reason == "not_connected"
        ));
    }

    #[test]
    fn disabled_clipboard_refuses_an_image() {
        let (s, rx) = share("share-disabled", false);
        s.send(ShareCmd::Link(Some(1)));
        s.send(ShareCmd::Peer(Msg::BlobStart { id: 1, kind: BlobKind::ClipboardImage, len: 10 }));
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            ShareOut::ToPeer(1, Msg::BlobCancel { id: 1 })
        ));
    }

    #[test]
    fn what_was_meant_for_an_old_link_does_not_reach_a_new_one() {
        let (s, rx) = share("share-old-link", true);
        s.send(ShareCmd::Link(Some(1)));
        let old = s.link().expect("linked");
        s.send(ShareCmd::Link(None));
        assert!(s.link().is_none());
        s.send(ShareCmd::Link(Some(2)));
        let _ = old.send(Msg::ReleaseAll);
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "the old link is dead");
        s.link().expect("linked").send(Msg::BlobCancel { id: 2 }).unwrap();
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            ShareOut::ToPeer(2, Msg::BlobCancel { id: 2 })
        ));
    }

    #[test]
    fn blob_messages_are_routed_by_kind_and_id() {
        use crate::protocol::FILE_ID_BIT;
        let file = BlobKind::File { batch: 0, path: "a".into() };
        assert_eq!(route(&Msg::BlobStart { id: FILE_ID_BIT | 1, kind: file, len: 1 }), Route::File);
        assert_eq!(route(&Msg::BlobStart { id: 1, kind: BlobKind::ClipboardImage, len: 1 }), Route::Image);
        for m in [
            Msg::FilesOffer { batch: 1, root: None, count: 1, total: 1, empty_dirs: vec![], clip: false, drag: false },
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
}

//! Clipboard sharing (plain text).
//!
//! The clipboard travels with control: when control leaves a machine, that machine sends
//! its clipboard text to the other one (`Msg::Clipboard`), which puts it on its own
//! clipboard. Copy on one side, move the cursor across, paste on the other.
//!
//! Clipboard access can be slow, so it runs on a worker thread; callers (including the
//! input hook) only queue commands.

use crate::protocol::{Msg, Os, MAX_CLIPBOARD};
use log::{debug, info, warn};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;

enum Cmd {
    /// Send our clipboard text over this link, unless the peer already has it.
    Push(Sender<Msg>),
    /// Text received from the peer: put it on our clipboard.
    Apply(String),
    /// New connection: the peer's clipboard is unknown again.
    Reset,
}

/// Handle to the clipboard worker. While disabled every call is ignored.
#[derive(Clone)]
pub struct ClipSync {
    tx: Option<Sender<Cmd>>,
    enabled: Arc<AtomicBool>,
}

impl ClipSync {
    /// Always starts the worker, so sharing can be turned on later with `set_enabled`.
    pub fn new(enabled: bool) -> ClipSync {
        let enabled = Arc::new(AtomicBool::new(enabled));
        let (tx, rx) = mpsc::channel();
        match thread::Builder::new().name("clipboard".into()).spawn(move || worker(rx)) {
            Ok(_) => ClipSync { tx: Some(tx), enabled },
            Err(e) => {
                warn!("clipboard sharing disabled: {e}");
                ClipSync { tx: None, enabled }
            }
        }
    }

    pub fn set_enabled(&self, on: bool) {
        // Turning it back on: what the peer has may have changed meanwhile.
        if on && !self.enabled.swap(true, Ordering::SeqCst) {
            self.send(Cmd::Reset);
        }
        self.enabled.store(on, Ordering::SeqCst);
    }

    /// Control is leaving this machine: send our clipboard to the peer behind `link`.
    pub fn push(&self, link: &Sender<Msg>) {
        if !self.enabled() {
            return;
        }
        self.send(Cmd::Push(link.clone()));
    }

    pub fn apply(&self, text: String) {
        if !self.enabled() {
            return;
        }
        self.send(Cmd::Apply(text));
    }

    pub fn reset(&self) {
        if !self.enabled() {
            return;
        }
        self.send(Cmd::Reset);
    }

    fn enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    fn send(&self, cmd: Cmd) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(cmd);
        }
    }
}

fn worker(rx: Receiver<Cmd>) {
    let mut cb = match arboard::Clipboard::new() {
        Ok(cb) => cb,
        Err(e) => {
            warn!("clipboard unavailable, sharing disabled: {e}");
            return;
        }
    };
    let mut state = SyncState::default();
    for cmd in rx {
        match cmd {
            Cmd::Reset => state = SyncState::default(),
            Cmd::Push(link) => {
                // Not text (image, files, empty): nothing to share.
                let Ok(text) = cb.get_text() else { continue };
                if let Some(text) = state.outgoing(text) {
                    debug!("clipboard: sending {} bytes", text.len());
                    let _ = link.send(Msg::Clipboard { text });
                }
            }
            Cmd::Apply(text) => {
                let text = normalize_newlines(&text, Os::current());
                match cb.set_text(text.clone()) {
                    Ok(()) => {
                        info!("clipboard: received {} bytes", text.len());
                        state.received(text);
                    }
                    Err(e) => warn!("clipboard: cannot set text: {e}"),
                }
            }
        }
    }
}

/// Remembers the text both sides are known to share, so an unchanged clipboard is not
/// sent back and forth on every switch.
#[derive(Default)]
struct SyncState {
    shared: Option<String>,
}

impl SyncState {
    /// Returns the text to send, or `None` if it is empty, too large or already shared.
    fn outgoing(&mut self, text: String) -> Option<String> {
        if text.is_empty() || self.shared.as_deref() == Some(text.as_str()) {
            return None;
        }
        if text.len() > MAX_CLIPBOARD {
            warn!("clipboard: {} bytes is over the {} byte limit, not shared", text.len(), MAX_CLIPBOARD);
            return None;
        }
        self.shared = Some(text.clone());
        Some(text)
    }

    fn received(&mut self, text: String) {
        self.shared = Some(text);
    }
}

/// Windows text uses CRLF line endings, macOS uses LF.
fn normalize_newlines(text: &str, os: Os) -> String {
    let lf = text.replace("\r\n", "\n");
    match os {
        Os::Windows => lf.replace('\n', "\r\n"),
        Os::MacOS => lf,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newlines() {
        assert_eq!(normalize_newlines("a\r\nb\nc", Os::MacOS), "a\nb\nc");
        assert_eq!(normalize_newlines("a\r\nb\nc", Os::Windows), "a\r\nb\r\nc");
    }

    #[test]
    fn sends_only_changes() {
        let mut s = SyncState::default();
        assert_eq!(s.outgoing("hi".into()), Some("hi".into()));
        assert_eq!(s.outgoing("hi".into()), None); // unchanged
        s.received("from peer".into());
        assert_eq!(s.outgoing("from peer".into()), None); // peer already has it
        assert_eq!(s.outgoing(String::new()), None);
        assert_eq!(s.outgoing("x".repeat(MAX_CLIPBOARD + 1)), None);
        assert_eq!(s.outgoing("new".into()), Some("new".into()));
    }
}

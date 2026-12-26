//! What dragging files needs from the desktop: finding what is being dragged here, and dragging
//! the placeholders of what was dragged over from the other machine.

use std::path::PathBuf;
use std::sync::mpsc::Sender;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::MacUi;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::WinUi;
#[cfg(any(windows, test))]
mod winparts;

mod turns;

type Reply = Box<dyn FnOnce(Option<Vec<PathBuf>>) + Send>;

/// What happens to the window of `DragUi::show`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum UiEvent {
    /// The window is under the cursor: a button press on it starts the drag.
    Ready,
    /// The OS drag started.
    Began,
    /// The OS drag is over.
    Ended { dropped: bool },
}

/// No method may block: the input hook reaches them through `Share::send`.
pub trait DragUi: Send + Sync {
    /// The left button went down here.
    fn arm(&self);
    /// What is being dragged: `reply` is called within 150 ms.
    fn probe(&self, reply: Box<dyn FnOnce(Option<Vec<PathBuf>>) + Send>);
    /// A window at the cursor from which to drag `items` (path, is a folder). It replaces any
    /// window still up.
    fn show(&self, items: Vec<(PathBuf, bool)>, events: Sender<UiEvent>);
    /// Removes the window.
    fn cancel(&self);
}

/// No dragging of files.
#[cfg(test)]
pub struct NoUi;

#[cfg(test)]
impl DragUi for NoUi {
    fn arm(&self) {}
    fn probe(&self, reply: Box<dyn FnOnce(Option<Vec<PathBuf>>) + Send>) {
        reply(None);
    }
    fn show(&self, _items: Vec<(PathBuf, bool)>, _events: Sender<UiEvent>) {}
    fn cancel(&self) {}
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use std::sync::Mutex;

    /// The items and event sender of one `show`.
    pub type Shown = (Vec<(PathBuf, bool)>, Sender<UiEvent>);

    /// Records what it is asked; a probe finds `dragged`.
    #[derive(Default)]
    pub struct FakeUi {
        pub dragged: Option<Vec<PathBuf>>,
        pub calls: Mutex<Vec<&'static str>>,
        pub shown: Mutex<Vec<Shown>>,
        /// The thread of each `show`.
        pub shown_on: Mutex<Vec<String>>,
    }

    impl DragUi for FakeUi {
        fn arm(&self) {
            self.calls.lock().unwrap().push("arm");
        }
        fn probe(&self, reply: Box<dyn FnOnce(Option<Vec<PathBuf>>) + Send>) {
            self.calls.lock().unwrap().push("probe");
            reply(self.dragged.clone());
        }
        fn show(&self, items: Vec<(PathBuf, bool)>, events: Sender<UiEvent>) {
            self.calls.lock().unwrap().push("show");
            self.shown_on.lock().unwrap().push(std::thread::current().name().unwrap_or_default().into());
            self.shown.lock().unwrap().push((items, events));
        }
        fn cancel(&self) {
            self.calls.lock().unwrap().push("cancel");
        }
    }
}

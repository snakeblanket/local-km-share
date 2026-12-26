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

/// Files being dragged. That they are, and how many, is known long before all their paths are:
/// macOS hands these over one by one, 5,000 in several seconds.
pub struct Listing {
    pub first: PathBuf,
    pub count: usize,
    /// All of them, copied; `None` if any cannot be had, as when the drag ends too early. Waits
    /// for them, so not on a thread that must not block. What is not asked for, or no longer waited for, may stop being read.
    pub paths: Box<dyn FnOnce() -> Option<Vec<PathBuf>> + Send>,
}

/// What a probe finds.
pub enum Seen {
    /// No drag, or not one of files.
    Nothing,
    Files(Listing),
    /// It could not be told, or not in time: there may be files.
    Unknown,
}

type Reply = Box<dyn FnOnce(Seen) + Send>;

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
    /// The left button went down here, or Esc cancelled what was dragged with it: `probe` is to
    /// find only what is dragged from now on.
    fn arm(&self);
    /// What is being dragged: `reply` is called within 150 ms. It must not
    /// wait for the `Listing`'s paths; those may come later.
    fn probe(&self, reply: Box<dyn FnOnce(Seen) + Send>);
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
    fn probe(&self, reply: Box<dyn FnOnce(Seen) + Send>) {
        reply(Seen::Nothing);
    }
    fn show(&self, _items: Vec<(PathBuf, bool)>, _events: Sender<UiEvent>) {}
    fn cancel(&self) {}
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;

    /// The items and event sender of one `show`.
    pub type Shown = (Vec<(PathBuf, bool)>, Sender<UiEvent>);

    /// Records what it is asked; a probe finds `dragged`.
    #[derive(Default)]
    pub struct FakeUi {
        pub dragged: Option<Vec<PathBuf>>,
        /// Without `dragged`: it cannot tell.
        pub unsure: bool,
        /// How long its paths take to come after the reply.
        pub listing_takes: Duration,
        /// They never come in full.
        pub listing_fails: bool,
        pub calls: Mutex<Vec<&'static str>>,
        pub shown: Mutex<Vec<Shown>>,
        /// The thread of each `show`.
        pub shown_on: Mutex<Vec<String>>,
    }

    impl DragUi for FakeUi {
        fn arm(&self) {
            self.calls.lock().unwrap().push("arm");
        }
        fn probe(&self, reply: Box<dyn FnOnce(Seen) + Send>) {
            self.calls.lock().unwrap().push("probe");
            let (takes, fails) = (self.listing_takes, self.listing_fails);
            let Some(paths) = self.dragged.clone() else {
                return reply(if self.unsure { Seen::Unknown } else { Seen::Nothing });
            };
            reply(Seen::Files(Listing {
                first: paths[0].clone(),
                count: paths.len(),
                paths: Box::new(move || {
                    std::thread::sleep(takes);
                    (!fails).then_some(paths)
                }),
            }));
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

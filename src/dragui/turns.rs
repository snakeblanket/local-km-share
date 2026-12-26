//! Which drag windows may still do something, on any OS.

use std::sync::atomic::{AtomicU64, Ordering};

/// The windows are numbered from 1.
#[derive(Default)]
pub struct Turns {
    shown: AtomicU64,
    /// This window and all before it are cancelled.
    cancelled: AtomicU64,
}

impl Turns {
    pub fn show(&self) -> u64 {
        self.shown.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Returns the window cancelled.
    pub fn cancel(&self) -> u64 {
        let turn = self.shown.load(Ordering::SeqCst);
        self.cancelled.fetch_max(turn, Ordering::SeqCst);
        turn
    }

    /// A drop from this window may still get its files, also when a newer window has replaced it.
    /// On macOS its drag may go on until then; on Windows it is ended (`winparts::next`), and only
    /// a drop already under way completes.
    pub fn may_drop(&self, turn: u64) -> bool {
        turn > self.cancelled.load(Ordering::SeqCst)
    }

    /// This window may be shown and start its drag.
    pub fn may_start(&self, turn: u64) -> bool {
        self.may_drop(turn) && turn == self.shown.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancelled_window_does_nothing_more() {
        let turns = Turns::default();
        let first = turns.show();
        assert!(turns.may_start(first) && turns.may_drop(first));
        assert_eq!(turns.cancel(), first);
        assert!(!turns.may_start(first) && !turns.may_drop(first));
        let second = turns.show();
        assert!(turns.may_start(second) && !turns.may_start(first) && !turns.may_drop(first));
    }

    #[test]
    fn a_replaced_window_starts_nothing_but_its_drop_completes() {
        let turns = Turns::default();
        let (first, second) = (turns.show(), turns.show());
        assert!(!turns.may_start(first) && turns.may_drop(first));
        assert!(turns.may_start(second));
        turns.cancel();
        assert!(!turns.may_drop(first) && !turns.may_drop(second));
    }
}

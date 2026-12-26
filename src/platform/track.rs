//! What a mouse position seen by the Windows hook means, kept apart from Windows so that it is
//! tested anywhere.

/// While locked the cursor is parked at `anchor` and moves are measured from there.
pub struct Track {
    anchor: Option<(i32, i32)>,
    /// Locked, and no move has shown yet that the cursor got to `anchor`.
    fresh: bool,
    last: Option<(i32, i32)>,
}

#[derive(Debug, PartialEq)]
pub enum Moved {
    By(i32, i32),
    /// Not a movement: swallow it, and put the cursor back here.
    Park(i32, i32),
}

impl Track {
    pub const fn new() -> Track {
        Track { anchor: None, fresh: false, last: None }
    }

    pub fn lock(&mut self, anchor: (i32, i32)) {
        *self = Track { anchor: Some(anchor), fresh: true, last: Some(anchor) };
    }

    pub fn unlock(&mut self) {
        self.anchor = None;
    }

    /// The cursor was put at `at`.
    pub fn placed(&mut self, at: (i32, i32)) {
        self.last = Some(at);
    }

    pub fn moved(&mut self, x: i32, y: i32) -> Moved {
        let Some((ax, ay)) = self.anchor else {
            let (lx, ly) = self.last.replace((x, y)).unwrap_or((x, y));
            return Moved::By(x - lx, y - ly);
        };
        // The lock does not come from the hook thread alone. A move let through just before it may
        // take effect after the cursor was parked; this one then starts from where that ended.
        if self.fresh && (x, y) != (ax, ay) {
            self.fresh = false;
            return Moved::Park(ax, ay);
        }
        Moved::By(x - ax, y - ay)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_are_measured_from_the_last_one() {
        let mut t = Track::new();
        assert_eq!(t.moved(10, 10), Moved::By(0, 0), "nothing to measure from");
        assert_eq!(t.moved(13, 9), Moved::By(3, -1));
        t.placed((100, 100));
        assert_eq!(t.moved(101, 100), Moved::By(1, 0));
    }

    #[test]
    fn a_move_from_where_the_cursor_was_before_the_lock_is_none() {
        let mut t = Track::new();
        t.moved(1919, 500);
        t.lock((960, 540));
        assert_eq!(t.moved(1920, 501), Moved::Park(960, 540));
        assert_eq!(t.moved(962, 539), Moved::By(2, -1));
        assert_eq!(t.moved(961, 540), Moved::By(1, 0), "it never leaves the anchor");
    }

    #[test]
    fn parking_seen_as_a_move_does_not_count_as_the_first() {
        let mut t = Track::new();
        t.lock((960, 540));
        assert_eq!(t.moved(960, 540), Moved::By(0, 0));
        assert_eq!(t.moved(1920, 500), Moved::Park(960, 540));
    }

    #[test]
    fn unlocked_it_goes_on_from_the_anchor_and_every_lock_is_fresh() {
        let mut t = Track::new();
        t.lock((960, 540));
        t.moved(0, 0);
        t.unlock();
        assert_eq!(t.moved(961, 540), Moved::By(1, 0));
        t.lock((960, 540));
        assert_eq!(t.moved(0, 0), Moved::Park(960, 540));
    }
}

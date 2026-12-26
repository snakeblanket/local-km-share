//! The sending side of drag-and-drop: whether a crossing waits for word of what is dragged
//! here, and which answer it goes by.

use crate::dragstate::{crossing, Crossing};
use std::time::Instant;

struct Probe {
    number: u64,
    /// Where the crossing goes on once answered.
    ratio: f32,
    since: Instant,
}

/// One press of this machine's left button, from the `ShareCmd::DragArm` it was told with.
#[derive(Default)]
pub struct Source {
    /// The button is down, and control has not gone over since.
    held: bool,
    /// Asked for this press, and not used up yet.
    probe: Option<Probe>,
    /// Probes so far: the number of the last.
    probes: u64,
    /// The button is down and its files went over.
    carrying: bool,
}

impl Source {
    pub fn press(&mut self) {
        self.end();
        self.held = true;
    }

    /// The button is up, or its release may no longer be heard of.
    pub fn end(&mut self) {
        *self = Source { probes: self.probes, ..Source::default() };
    }

    /// The cursor or the hotkey crosses at `ratio`. On `Crossing::Probe` ask for `number()`.
    pub fn cross(&mut self, ratio: f32, now: Instant) -> Crossing {
        let what = crossing(self.held, self.probe.as_ref().map(|p| p.since), now);
        if what == Crossing::Probe {
            self.probes += 1;
            self.probe = Some(Probe { number: self.probes, ratio, since: now });
        }
        what
    }

    pub fn number(&self) -> u64 {
        self.probes
    }

    /// Where to cross with the answer to probe `number`; `None` if nothing waits for it any
    /// more. The crossing then waits on from `now`, as ending the drag here takes a moment.
    pub fn answered(&mut self, number: u64, now: Instant) -> Option<f32> {
        let held = self.held;
        let probe = self.probe.as_mut().filter(|p| p.number == number)?;
        // Too late: the next crossing goes without the files.
        if crossing(held, Some(probe.since), now) != Crossing::Wait {
            return None;
        }
        probe.since = now;
        Some(probe.ratio)
    }

    /// Control went over, with files or without. A second crossing of the same press takes none:
    /// the drag was ended here, or found not to be one of files.
    pub fn crossed(&mut self, files: bool) {
        self.end();
        self.carrying = files;
    }

    /// The other machine drags files on for a button that is still down here.
    pub fn carrying(&self) -> bool {
        self.carrying
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn pressed() -> (Source, Instant) {
        let mut s = Source::default();
        s.press();
        (s, Instant::now())
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn without_the_button_nothing_is_asked() {
        let now = Instant::now();
        assert_eq!(Source::default().cross(0.5, now), Crossing::Cross);
        let (mut s, now) = pressed();
        s.end();
        assert_eq!(s.cross(0.5, now), Crossing::Cross);
    }

    #[test]
    fn the_answer_crosses_where_the_probe_was_asked() {
        let (mut s, now) = pressed();
        assert_eq!(s.cross(0.25, now), Crossing::Probe);
        assert_eq!(s.cross(0.75, now + ms(10)), Crossing::Wait);
        assert_eq!(s.answered(s.number(), now + ms(100)), Some(0.25));
    }

    #[test]
    fn an_answer_nobody_waits_for_is_ignored() {
        let (mut s, now) = pressed();
        assert_eq!(s.answered(0, now), None, "nothing was asked");
        s.cross(0.5, now);
        let first = s.number();
        s.end();
        assert_eq!(s.answered(first, now), None, "released");
        s.press();
        s.cross(0.5, now);
        assert_eq!(s.answered(first, now), None, "of the press before");
        assert_eq!(s.answered(s.number(), now), Some(0.5));
    }

    #[test]
    fn without_an_answer_in_time_it_crosses_and_a_late_one_is_ignored() {
        let (mut s, now) = pressed();
        s.cross(0.5, now);
        assert_eq!(s.answered(s.number(), now + ms(400)), None);
        assert_eq!(s.cross(0.5, now + ms(400)), Crossing::Cross);
    }

    #[test]
    fn nothing_crosses_between_the_answer_and_the_end_of_the_drag_here() {
        let (mut s, now) = pressed();
        s.cross(0.5, now);
        let answer = now + ms(390);
        assert!(s.answered(s.number(), answer).is_some());
        assert_eq!(s.cross(0.5, answer + ms(50)), Crossing::Wait);
        assert!(s.answered(s.number(), answer + ms(50)).is_some());
        s.end();
        assert_eq!(s.answered(s.number(), answer + ms(60)), None, "released meanwhile");
    }

    #[test]
    fn one_press_takes_files_over_once() {
        for files in [true, false] {
            let (mut s, now) = pressed();
            s.cross(0.5, now);
            s.crossed(files);
            assert_eq!(s.carrying(), files);
            assert_eq!(s.answered(s.number(), now), None);
            assert_eq!(s.cross(0.5, now), Crossing::Cross, "back here with the button still down");
            s.end();
            assert!(!s.carrying());
        }
    }
}

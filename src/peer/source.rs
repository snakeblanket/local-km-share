//! The sending side of drag-and-drop: whether a crossing waits for word of what is dragged
//! here, and which answer it goes by.

use crate::dragstate::{crossing, Crossing, FILES_WAIT, PROBE_WAIT};
use crate::share::{Dragged, Found, Refused};
use std::time::Instant;

struct Probe {
    number: u64,
    /// Where the crossing goes on once answered.
    ratio: f32,
    /// How long the crossing waits.
    until: Instant,
    /// The first of the files dragged, once known to be files; their drag here was ended.
    files: Option<String>,
}

/// What to do on word that files are dragged here.
#[derive(Debug, PartialEq)]
pub enum Word {
    /// Nobody waits for it, or the button is up.
    Ignore,
    /// End the drag here; the crossing waits on for the files.
    End,
    /// Control went over without waiting any longer: end the drag here, and tell the user.
    EndLate(Refused),
}

/// Control goes over.
#[derive(Debug, PartialEq)]
pub struct Over {
    pub ratio: f32,
    pub files: Option<Dragged>,
    /// Files whose drag was ended here without their going over: the user is told.
    pub refused: Option<Refused>,
}

fn too_slow(name: String) -> Refused {
    Refused { name, reason: "timeout".into() }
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
    /// The button is down, and control went over with this probe unanswered.
    late: Option<u64>,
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
        let what = crossing(self.held, self.probe.as_ref().map(|p| p.until), now);
        if what == Crossing::Probe {
            self.probes += 1;
            self.probe = Some(Probe { number: self.probes, ratio, until: now + PROBE_WAIT, files: None });
        }
        what
    }

    pub fn number(&self) -> u64 {
        self.probes
    }

    /// Word that what probe `number` asks about are files. Even after the wait, as long as the
    /// button is down: its release would drop them here.
    pub fn dragging(&mut self, number: u64, name: String, now: Instant) -> Word {
        if self.late.take_if(|late| *late == number).is_some() {
            return Word::EndLate(too_slow(name));
        }
        let Some(probe) = self.probe.as_mut().filter(|p| p.number == number) else { return Word::Ignore };
        probe.until = now + FILES_WAIT;
        probe.files = Some(name);
        Word::End
    }

    /// The answer to probe `number`: how control goes over now, if it still waits for that and
    /// `may_cross`.
    pub fn answered(&mut self, number: u64, found: Found, may_cross: bool, now: Instant) -> Option<Over> {
        let probe = self.probe.as_ref().filter(|p| p.number == number)?;
        // Too late: the next crossing goes without the files.
        if !may_cross || crossing(self.held, Some(probe.until), now) != Crossing::Wait {
            return None;
        }
        let (files, refused) = match found {
            Found::Nothing => (None, None),
            Found::Files(files) => (Some(files), None),
            Found::Refused(refused) => (None, Some(refused)),
        };
        Some(Over { ratio: probe.ratio, files, refused })
    }

    /// How control goes over at `ratio` without an answer.
    pub fn unanswered(&self, ratio: f32) -> Over {
        let refused = self.probe.as_ref().and_then(|p| p.files.clone()).map(too_slow);
        Over { ratio, files: None, refused }
    }

    /// Control went over, with files or without. A second crossing of the same press takes none:
    /// the drag was ended here, or found not to be one of files.
    pub fn crossed(&mut self, files: bool) {
        let late = self.probe.take().filter(|p| p.files.is_none()).map(|p| p.number);
        self.end();
        (self.carrying, self.late) = (files, late.filter(|_| !files));
    }

    /// The other machine drags files on for a button that is still down here.
    pub fn carrying(&self) -> bool {
        self.carrying
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::DragItem;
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

    fn files() -> Dragged {
        Dragged { paths: vec!["/a".into()], items: vec![DragItem { name: "a".into(), dir: false }] }
    }

    fn refused(reason: &str) -> Refused {
        Refused { name: "a".into(), reason: reason.into() }
    }

    fn over(ratio: f32, files: Option<Dragged>, refused: Option<Refused>) -> Option<Over> {
        Some(Over { ratio, files, refused })
    }

    #[test]
    fn the_answer_crosses_where_the_probe_was_asked() {
        let (mut s, now) = pressed();
        assert_eq!(s.cross(0.25, now), Crossing::Probe);
        assert_eq!(s.cross(0.75, now + ms(10)), Crossing::Wait);
        assert_eq!(s.answered(1, Found::Nothing, false, now), None, "not from this state");
        assert_eq!(s.answered(1, Found::Nothing, true, now + ms(100)), over(0.25, None, None));
    }

    #[test]
    fn the_drag_here_ends_before_files_go_over_or_stay() {
        for (found, expected) in [
            (Found::Files(files()), over(0.5, Some(files()), None)),
            (Found::Refused(refused("too_many")), over(0.5, None, Some(refused("too_many")))),
        ] {
            let (mut s, now) = pressed();
            s.cross(0.5, now);
            assert_eq!(s.dragging(1, "a".into(), now + ms(100)), Word::End);
            assert_eq!(s.answered(1, found, true, now + ms(110)), expected);
        }
    }

    #[test]
    fn an_answer_nobody_waits_for_is_ignored() {
        let (mut s, now) = pressed();
        assert_eq!(s.answered(0, Found::Nothing, true, now), None, "nothing was asked");
        s.cross(0.5, now);
        s.end();
        assert_eq!(s.dragging(1, "a".into(), now), Word::Ignore, "released");
        assert_eq!(s.answered(1, Found::Files(files()), true, now), None, "released");
        s.press();
        s.cross(0.5, now);
        assert_eq!(s.dragging(1, "a".into(), now), Word::Ignore, "of the press before");
        assert_eq!(s.answered(1, Found::Files(files()), true, now), None, "of the press before");
        assert_eq!(s.answered(2, Found::Nothing, true, now), over(0.5, None, None));
    }

    #[test]
    fn released_while_the_drag_here_ends_nothing_goes_over() {
        let (mut s, now) = pressed();
        s.cross(0.5, now);
        assert_eq!(s.dragging(1, "a".into(), now), Word::End);
        s.end();
        assert_eq!(s.answered(1, Found::Files(files()), true, now), None);
    }

    #[test]
    fn without_an_answer_in_time_it_crosses_and_a_late_one_is_ignored() {
        let (mut s, now) = pressed();
        s.cross(0.5, now);
        assert_eq!(s.answered(1, Found::Nothing, true, now + ms(400)), None);
        assert_eq!(s.cross(0.75, now + ms(400)), Crossing::Cross);
        assert_eq!(Some(s.unanswered(0.75)), over(0.75, None, None));
    }

    #[test]
    fn files_not_looked_at_in_time_are_refused() {
        let (mut s, now) = pressed();
        s.cross(0.5, now);
        let word = now + ms(390);
        assert_eq!(s.dragging(1, "a".into(), word), Word::End);
        assert_eq!(s.cross(0.5, word + FILES_WAIT - ms(1)), Crossing::Wait, "it waits on from there");
        assert_eq!(s.cross(0.5, word + FILES_WAIT), Crossing::Cross);
        assert_eq!(Some(s.unanswered(0.5)), over(0.5, None, Some(refused("timeout"))));
        s.crossed(false);
        assert_eq!(s.dragging(1, "a".into(), word), Word::Ignore, "ended already");
        assert_eq!(s.answered(1, Found::Files(files()), true, word), None);
    }

    #[test]
    fn a_long_list_is_waited_for() {
        let (mut s, now) = pressed();
        s.cross(0.5, now);
        assert_eq!(s.dragging(1, "a".into(), now + ms(20)), Word::End);
        assert_eq!(s.cross(0.5, now + ms(5000)), Crossing::Wait);
        assert_eq!(s.answered(1, Found::Files(files()), true, now + ms(5000)), over(0.5, Some(files()), None));
    }

    #[test]
    fn word_of_files_after_control_went_over_still_ends_their_drag() {
        let (mut s, now) = pressed();
        s.cross(0.5, now);
        s.crossed(false);
        assert_eq!(s.dragging(1, "a".into(), now + ms(500)), Word::EndLate(refused("timeout")));
        assert_eq!(s.dragging(1, "a".into(), now + ms(500)), Word::Ignore, "once");
        assert_eq!(s.answered(1, Found::Files(files()), true, now), None);

        let (mut s, now) = pressed();
        s.cross(0.5, now);
        s.crossed(false);
        s.end();
        assert_eq!(s.dragging(1, "a".into(), now), Word::Ignore, "released");
    }

    #[test]
    fn one_press_takes_files_over_once() {
        for files in [true, false] {
            let (mut s, now) = pressed();
            s.cross(0.5, now);
            s.crossed(files);
            assert_eq!(s.carrying(), files);
            assert_eq!(s.cross(0.5, now), Crossing::Cross, "back here with the button still down");
            s.end();
            assert!(!s.carrying());
        }
    }
}

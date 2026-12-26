//! The sending side of drag-and-drop: whether a crossing waits for word of what is dragged
//! here, and which answer it goes by.

use crate::dragstate::{crossing, Crossing, FILES_WAIT, PROBE_WAIT};
use crate::share::{Dragged, Found, Refused};
use std::time::Instant;

/// What is known of the drag a probe asks about. Files cross, or stay, only once it is `Ended`:
/// the button's release would drop them here.
#[derive(Debug, PartialEq)]
enum Drag {
    Unknown,
    /// Files, the first of this name. Their list is still being read, and may be gone once the
    /// drag ends.
    On(String),
    /// Esc is on its way.
    Ending(String),
    Ended(String),
}

struct Probe {
    number: u64,
    /// Where the crossing goes on once answered.
    ratio: f32,
    /// By the switch hotkey, not (only) at the edge.
    hotkey: bool,
    /// How long the crossing waits.
    until: Instant,
    drag: Drag,
}

/// What a crossing does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    /// Go over with `unanswered`.
    Cross,
    /// Ask for `number`.
    Probe,
    Wait,
    /// The list does not come. End the drag, off the hook thread, then go over with `given_up`.
    EndDrag,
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

    /// The cursor or the hotkey crosses at `ratio`.
    pub fn cross(&mut self, ratio: f32, hotkey: bool, now: Instant) -> Step {
        if let Some(probe) = &mut self.probe {
            probe.hotkey |= hotkey;
        }
        match crossing(self.held, self.probe.as_ref().map(|p| p.until), now) {
            Crossing::Wait => Step::Wait,
            Crossing::Probe => {
                self.probes += 1;
                let until = now + PROBE_WAIT;
                self.probe = Some(Probe { number: self.probes, ratio, hotkey, until, drag: Drag::Unknown });
                Step::Probe
            }
            Crossing::Cross => match &mut self.probe {
                Some(probe) if matches!(probe.drag, Drag::On(_)) => {
                    probe.until = now + PROBE_WAIT; // for that to be done
                    Step::EndDrag
                }
                Some(Probe { drag: Drag::Ending(_), .. }) => Step::Wait,
                _ => Step::Cross,
            },
        }
    }

    /// The cursor is off the edge: control must not go over from there later. An ended drag
    /// still does, as its files would be lost.
    pub fn left_edge(&mut self) {
        self.probe.take_if(|p| !p.hotkey && matches!(p.drag, Drag::Unknown | Drag::On(_)));
    }

    /// The last probe.
    pub fn number(&self) -> u64 {
        self.probes
    }

    fn probe(&mut self, number: u64) -> Option<&mut Probe> {
        self.probe.as_mut().filter(|p| p.number == number)
    }

    /// Word that what probe `number` asks about are files: the crossing waits on for them. If
    /// control went over already, end the drag here now, and tell the user this.
    pub fn dragging(&mut self, number: u64, name: String, now: Instant) -> Option<Refused> {
        if self.late.take_if(|late| *late == number).is_some() {
            return Some(too_slow(name));
        }
        let probe = self.probe(number)?;
        probe.until = now + FILES_WAIT;
        probe.drag = Drag::On(name);
        None
    }

    /// The list is read, or given up. Whether to end the drag here now; then say `ended`.
    pub fn end_drag(&mut self, number: u64, now: Instant) -> bool {
        let Some(probe) = self.probe(number) else { return false };
        let Drag::On(name) = &mut probe.drag else { return false };
        probe.drag = Drag::Ending(std::mem::take(name));
        probe.until = now + FILES_WAIT;
        true
    }

    pub fn ended(&mut self, number: u64) {
        let Some(probe) = self.probe(number) else { return };
        if let Drag::Ending(name) = &mut probe.drag {
            probe.drag = Drag::Ended(std::mem::take(name));
        }
    }

    /// The answer to probe `number`: how control goes over now, if it still waits for that and
    /// `may_cross`.
    pub fn answered(&mut self, number: u64, found: Found, may_cross: bool, now: Instant) -> Option<Over> {
        let held = self.held;
        let probe = self.probe(number)?;
        if !may_cross || crossing(held, Some(probe.until), now) != Crossing::Wait {
            return None;
        }
        let (files, refused) = match (&probe.drag, found) {
            (Drag::Unknown, Found::Nothing) => (None, None),
            (Drag::Ended(_), Found::Files(files)) => (Some(files), None),
            (Drag::Ended(_), Found::Refused(refused)) => (None, Some(refused)),
            _ => return None,
        };
        Some(Over { ratio: probe.ratio, files, refused })
    }

    /// After `Step::EndDrag`: how control goes over now.
    pub fn given_up(&mut self, number: u64, may_cross: bool) -> Option<Over> {
        let ratio = self.probe(number).filter(|p| may_cross && matches!(p.drag, Drag::Ended(_)))?.ratio;
        Some(self.unanswered(ratio))
    }

    /// How control goes over at `ratio` without an answer.
    pub fn unanswered(&self, ratio: f32) -> Over {
        let refused = match self.probe.as_ref().map(|p| &p.drag) {
            Some(Drag::Ended(name)) => Some(too_slow(name.clone())),
            _ => None,
        };
        Over { ratio, files: None, refused }
    }

    /// Control went over, with files or without. A second crossing of the same press takes none:
    /// the drag was ended here, or found not to be one of files.
    pub fn crossed(&mut self, files: bool) {
        let late = self.probe.take().filter(|p| p.drag == Drag::Unknown).map(|p| p.number);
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

    fn files() -> Dragged {
        Dragged { paths: vec!["/a".into()], items: vec![DragItem { name: "a".into(), dir: false }] }
    }

    fn refused(reason: &str) -> Refused {
        Refused { name: "a".into(), reason: reason.into() }
    }

    fn over(ratio: f32, files: Option<Dragged>, refused: Option<Refused>) -> Option<Over> {
        Some(Over { ratio, files, refused })
    }

    /// Pressed, probe 1 made at the edge at 0.5, and word that files are dragged.
    fn dragging() -> (Source, Instant) {
        let (mut s, now) = pressed();
        assert_eq!(s.cross(0.5, false, now), Step::Probe);
        assert_eq!(s.dragging(1, "a".into(), now), None);
        (s, now)
    }

    #[test]
    fn without_the_button_nothing_is_asked() {
        let now = Instant::now();
        assert_eq!(Source::default().cross(0.5, false, now), Step::Cross);
        let (mut s, now) = pressed();
        s.end();
        assert_eq!(s.cross(0.5, false, now), Step::Cross);
    }

    #[test]
    fn the_answer_crosses_where_the_probe_was_asked() {
        let (mut s, now) = pressed();
        assert_eq!(s.cross(0.25, false, now), Step::Probe);
        assert_eq!(s.cross(0.75, false, now + ms(10)), Step::Wait);
        assert_eq!(s.answered(1, Found::Nothing, false, now), None, "not from this state");
        assert_eq!(s.answered(1, Found::Nothing, true, now + ms(100)), over(0.25, None, None));
    }

    #[test]
    fn nothing_crosses_with_files_until_their_drag_here_has_ended() {
        for (found, expected) in [
            (Found::Files(files()), over(0.5, Some(files()), None)),
            (Found::Refused(refused("too_many")), over(0.5, None, Some(refused("too_many")))),
        ] {
            let (mut s, now) = dragging();
            assert_eq!(s.answered(1, found.clone(), true, now), None, "the list is not read");
            assert!(s.end_drag(1, now));
            assert_eq!(s.answered(1, found.clone(), true, now), None, "Esc is not sent yet");
            assert_eq!(s.cross(0.5, false, now), Step::Wait);
            assert_eq!(s.given_up(1, true), None);
            s.ended(1);
            assert_eq!(s.answered(1, Found::Nothing, true, now), None, "never after word of files");
            assert_eq!(s.answered(1, found, true, now), expected);
        }
    }

    #[test]
    fn the_drag_here_is_ended_once() {
        let (mut s, now) = dragging();
        assert!(s.end_drag(1, now));
        assert!(!s.end_drag(1, now));
        s.ended(1);
        assert!(!s.end_drag(1, now));
        let (mut s, now) = pressed();
        s.cross(0.5, false, now);
        assert!(!s.end_drag(1, now), "no word of files");
    }

    #[test]
    fn released_while_the_list_is_read_it_is_a_drop_here() {
        let (mut s, now) = dragging();
        s.end();
        assert!(!s.end_drag(1, now));
        assert_eq!(s.answered(1, Found::Files(files()), true, now), None);
    }

    #[test]
    fn released_while_the_drag_here_ends_nothing_goes_over() {
        let (mut s, now) = dragging();
        assert!(s.end_drag(1, now));
        s.end();
        s.ended(1);
        assert_eq!(s.answered(1, Found::Files(files()), true, now), None);
    }

    #[test]
    fn an_answer_nobody_waits_for_is_ignored() {
        let (mut s, now) = pressed();
        assert_eq!(s.answered(0, Found::Nothing, true, now), None, "nothing was asked");
        s.cross(0.5, false, now);
        s.end();
        assert_eq!(s.dragging(1, "a".into(), now), None, "released");
        s.press();
        s.cross(0.5, false, now);
        assert_eq!(s.dragging(1, "a".into(), now), None);
        assert!(!s.end_drag(1, now), "of the press before");
        assert_eq!(s.answered(1, Found::Nothing, true, now), None, "of the press before");
        assert_eq!(s.answered(2, Found::Nothing, true, now), over(0.5, None, None));
    }

    #[test]
    fn without_word_in_time_it_crosses_and_a_late_answer_is_ignored() {
        let (mut s, now) = pressed();
        s.cross(0.5, false, now);
        assert_eq!(s.answered(1, Found::Nothing, true, now + PROBE_WAIT), None);
        assert_eq!(s.cross(0.75, false, now + PROBE_WAIT), Step::Cross);
        assert_eq!(Some(s.unanswered(0.75)), over(0.75, None, None));
    }

    #[test]
    fn when_the_list_never_comes_the_drag_here_ends_before_control_goes_over() {
        let (mut s, now) = dragging();
        assert_eq!(s.cross(0.5, false, now + FILES_WAIT - ms(1)), Step::Wait);
        let late = now + FILES_WAIT;
        assert_eq!(s.cross(0.5, false, late), Step::EndDrag);
        assert_eq!(s.cross(0.5, false, late), Step::Wait, "asked once");
        assert!(s.end_drag(1, late));
        s.ended(1);
        assert_eq!(s.given_up(1, false), None);
        assert_eq!(s.given_up(1, true), over(0.5, None, Some(refused("timeout"))));
    }

    #[test]
    fn when_only_the_answer_never_comes_control_goes_over_and_the_user_is_told() {
        let (mut s, now) = dragging();
        s.end_drag(1, now + ms(3000));
        s.ended(1);
        assert_eq!(s.cross(0.5, false, now + ms(3000)), Step::Wait);
        assert_eq!(s.cross(0.5, false, now + ms(3000) + FILES_WAIT), Step::Cross);
        assert_eq!(Some(s.unanswered(0.5)), over(0.5, None, Some(refused("timeout"))));
        s.crossed(false);
        assert_eq!(s.dragging(1, "a".into(), now), None, "ended already");
    }

    #[test]
    fn a_probe_of_the_edge_is_dropped_when_the_cursor_leaves_it() {
        let (mut s, now) = pressed();
        s.cross(0.5, false, now);
        s.left_edge();
        assert_eq!(s.answered(1, Found::Nothing, true, now), None);
        assert_eq!(s.cross(0.5, false, now), Step::Probe, "asked again at the next touch");
        assert_eq!(s.number(), 2);

        let (mut s, now) = dragging();
        s.left_edge();
        assert!(!s.end_drag(1, now), "the drag goes on here");
    }

    #[test]
    fn leaving_the_edge_changes_nothing_for_the_hotkey_or_an_ended_drag() {
        let (mut s, now) = pressed();
        s.cross(0.5, true, now);
        s.left_edge();
        assert_eq!(s.answered(1, Found::Nothing, true, now), over(0.5, None, None));

        let (mut s, now) = dragging();
        s.cross(0.5, true, now); // the hotkey, while the edge waits
        s.left_edge();
        assert!(s.end_drag(1, now));

        let (mut s, now) = dragging();
        s.end_drag(1, now);
        s.left_edge();
        s.ended(1);
        assert!(s.answered(1, Found::Files(files()), true, now).is_some(), "the files would be lost");
    }

    #[test]
    fn word_of_files_after_control_went_over_still_ends_their_drag() {
        let (mut s, now) = pressed();
        s.cross(0.5, false, now);
        s.crossed(false);
        assert_eq!(s.dragging(1, "a".into(), now), Some(refused("timeout")));
        assert_eq!(s.dragging(1, "a".into(), now), None, "once");
        assert_eq!(s.answered(1, Found::Files(files()), true, now), None);

        let (mut s, now) = pressed();
        s.cross(0.5, false, now);
        s.crossed(false);
        s.end();
        assert_eq!(s.dragging(1, "a".into(), now), None, "released");
    }

    #[test]
    fn one_press_takes_files_over_once() {
        for files in [true, false] {
            let (mut s, now) = pressed();
            s.cross(0.5, false, now);
            s.crossed(files);
            assert_eq!(s.carrying(), files);
            assert_eq!(s.cross(0.5, false, now), Step::Cross, "back here with the button still down");
            s.end();
            assert!(!s.carrying());
        }
    }
}

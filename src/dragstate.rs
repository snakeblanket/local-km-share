//! The decisions of drag-and-drop, without I/O.
//!
//! `DragState` follows one drag on the receiving side and says what to do at each step;
//! `crossing` says what the sending side does when the cursor reaches the other computer.

use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Input {
    Start,
    SourceReady,
    Began,
    Release,
    FilesReady,
    Leave,
    Cancel,
    Ended { dropped: bool },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    ShowSource,
    Press,
    /// The cursor goes where the other machine has moved it since `ShowSource`.
    Place,
    Lift,
    Escape,
    Freeze,
    Thaw,
    CancelSource,
    CancelFiles,
    Discard,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Phase {
    #[default]
    Idle,
    Preparing,
    Pressed,
    Dragging,
    Waiting,
    Finishing,
}

/// Which drag (they are counted), and how far it is. It never comes back once left.
pub type Turn = (u64, Phase);

#[derive(Default)]
pub struct DragState {
    number: u64,
    phase: Phase,
    released: bool,
    files: bool,
}

impl DragState {
    /// Takes in what happened and returns what to do about it, in order.
    pub fn step(&mut self, input: Input) -> Vec<Action> {
        use Action::*;
        use Phase::*;
        match (self.phase, input) {
            // Also from Finishing: a lost `Ended` must not stop all later drags.
            (Idle | Finishing, Input::Start) => {
                *self = DragState { number: self.number + 1, phase: Preparing, ..DragState::default() };
                vec![ShowSource]
            }
            (Preparing, Input::SourceReady) => {
                self.phase = Pressed;
                vec![Press]
            }
            (Pressed, Input::Began) => {
                if self.released {
                    // To where the button was released, and held there.
                    self.phase = Waiting;
                    let mut actions = vec![Place, Freeze];
                    if self.files {
                        self.phase = Finishing;
                        actions.extend([Thaw, Lift]);
                    }
                    actions
                } else {
                    self.phase = Dragging;
                    vec![Place]
                }
            }
            (Preparing | Pressed, Input::Release) if !self.released => {
                self.released = true;
                vec![Freeze]
            }
            (Preparing | Pressed | Dragging, Input::FilesReady) => {
                self.files = true;
                Vec::new()
            }
            (Dragging, Input::Release) => self.drop_or_wait(),
            (Waiting, Input::FilesReady) => {
                self.phase = Finishing;
                vec![Thaw, Lift]
            }
            // A released drag stays: its drop still completes without the other computer.
            (Preparing | Pressed, Input::Leave) if self.released => Vec::new(),
            (Preparing | Pressed | Dragging, Input::Leave) => self.cancel(),
            (_, Input::Cancel) => self.cancel(),
            (Dragging, Input::Ended { .. }) => {
                self.phase = Idle;
                vec![Lift, CancelFiles, Discard]
            }
            (Waiting, Input::Ended { .. }) => {
                self.phase = Idle;
                vec![Thaw, Lift, CancelFiles, Discard]
            }
            (Finishing, Input::Ended { dropped }) => {
                self.phase = Idle;
                if dropped {
                    Vec::new()
                } else {
                    vec![Discard]
                }
            }
            _ => Vec::new(),
        }
    }

    /// The button is up: drop now if the files are there, else hold the cursor until they are.
    fn drop_or_wait(&mut self) -> Vec<Action> {
        if self.files {
            self.phase = Phase::Finishing;
            vec![Action::Lift]
        } else {
            self.phase = Phase::Waiting;
            vec![Action::Freeze]
        }
    }

    /// Gives the drag up, undoing what its phase has done.
    fn cancel(&mut self) -> Vec<Action> {
        use Action::*;
        let mut actions = match self.phase {
            Phase::Preparing => vec![CancelSource, CancelFiles, Discard],
            Phase::Pressed => vec![Escape, Lift, CancelSource, CancelFiles, Discard],
            // The window refuses the drop before the button goes up: the drag may miss the Esc.
            Phase::Dragging | Phase::Waiting => vec![Escape, CancelSource, Lift, CancelFiles, Discard],
            Phase::Idle | Phase::Finishing => return Vec::new(),
        };
        if self.frozen() {
            actions.insert(0, Thaw);
        }
        self.phase = Phase::Idle;
        actions
    }

    /// The left button belongs to the drag. Not so once it has been lifted.
    pub fn active(&self) -> bool {
        !matches!(self.phase, Phase::Idle | Phase::Finishing)
    }

    /// Tells a timer whether the drag it was set for is still where it was.
    pub fn turn(&self) -> Turn {
        (self.number, self.phase)
    }

    /// Released, waiting for the drag to begin or for the files.
    pub fn frozen(&self) -> bool {
        match self.phase {
            Phase::Preparing | Phase::Pressed => self.released,
            phase => phase == Phase::Waiting,
        }
    }
}

/// How long a crossing waits for word of what is dragged.
pub const PROBE_WAIT: Duration = Duration::from_millis(400);
/// How long it waits for the list of files once there is word of them, as listing 5,000 takes
/// macOS seconds; and again for what they are.
pub const FILES_WAIT: Duration = Duration::from_secs(7);

/// Sending side: what an edge (or hotkey) crossing does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Crossing {
    Cross,
    Probe,
    Wait,
}

/// `until`: how long a probe already made is waited for.
pub fn crossing(left_held: bool, until: Option<Instant>, now: Instant) -> Crossing {
    match until {
        _ if !left_held => Crossing::Cross,
        None => Crossing::Probe,
        Some(until) if now < until => Crossing::Wait,
        // No answer in time: cross without the files.
        Some(_) => Crossing::Cross,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Action::*;
    use Input::*;

    fn run(s: &mut DragState, inputs: &[Input]) -> Vec<Action> {
        inputs.iter().flat_map(|&i| s.step(i)).collect()
    }

    fn after(inputs: &[Input]) -> DragState {
        let mut s = DragState::default();
        run(&mut s, inputs);
        s
    }

    const PREPARING: &[Input] = &[Start];
    const PRESSED: &[Input] = &[Start, SourceReady];
    const DRAGGING: &[Input] = &[Start, SourceReady, Began];
    const WAITING: &[Input] = &[Start, SourceReady, Began, Release];
    const FINISHING: &[Input] = &[Start, SourceReady, Began, FilesReady, Release];

    /// Nothing is left of the drag: no input but a new start does anything.
    fn assert_idle(s: &mut DragState) {
        assert!(!s.active() && !s.frozen());
        let others = [SourceReady, Began, Release, FilesReady, Leave, Cancel, Ended { dropped: false }];
        assert_eq!(run(s, &others), []);
        assert_eq!(s.step(Start), [ShowSource]);
    }

    #[test]
    fn start_shows_the_source() {
        let mut s = DragState::default();
        assert!(!s.active());
        assert_eq!(s.step(Start), [ShowSource]);
        assert!(s.active() && !s.frozen());
    }

    #[test]
    fn a_ready_source_is_pressed() {
        let mut s = after(PREPARING);
        assert_eq!(s.step(SourceReady), [Press]);
        assert!(s.active() && !s.frozen());
    }

    #[test]
    fn began_with_the_button_held_is_dragging() {
        let mut s = after(PRESSED);
        assert_eq!(s.step(Began), [Place]);
        assert!(s.active() && !s.frozen());
        assert_eq!(s.step(Release), [Freeze]);
    }

    #[test]
    fn began_after_release_and_files_drops_at_once() {
        for early in [[Release, FilesReady], [FilesReady, Release]] {
            let mut s = after(PRESSED);
            assert_eq!(run(&mut s, &early), [Freeze]);
            assert!(s.active() && s.frozen());
            assert_eq!(s.step(Began), [Place, Freeze, Thaw, Lift]);
            assert!(!s.active() && !s.frozen());
        }
    }

    #[test]
    fn began_after_release_alone_freezes() {
        let mut s = after(PRESSED);
        assert_eq!(run(&mut s, &[Release, Began]), [Freeze, Place, Freeze]);
        assert!(s.active() && s.frozen());
    }

    #[test]
    fn what_comes_before_the_drag_is_remembered() {
        let mut s = after(PREPARING);
        assert_eq!(run(&mut s, &[FilesReady, Release]), [Freeze]);
        assert!(s.active() && s.frozen());
        assert_eq!(run(&mut s, &[SourceReady, Began]), [Press, Place, Freeze, Thaw, Lift]);
    }

    #[test]
    fn release_while_dragging_drops_when_the_files_are_there() {
        let mut s = after(DRAGGING);
        assert_eq!(s.step(FilesReady), []);
        assert!(s.active() && !s.frozen());
        assert_eq!(s.step(Release), [Lift]);
        assert!(!s.active() && !s.frozen());
    }

    #[test]
    fn release_while_dragging_waits_for_missing_files() {
        let mut s = after(DRAGGING);
        assert_eq!(s.step(Release), [Freeze]);
        assert!(s.active() && s.frozen());
    }

    #[test]
    fn files_end_the_wait() {
        let mut s = after(WAITING);
        assert_eq!(s.step(FilesReady), [Thaw, Lift]);
        assert!(!s.active() && !s.frozen());
    }

    #[test]
    fn leaving_while_frozen_keeps_the_drop() {
        let mut s = after(WAITING);
        assert_eq!(s.step(Leave), []);
        assert!(s.active() && s.frozen());
        assert_eq!(s.step(FilesReady), [Thaw, Lift]);
    }

    #[test]
    fn leaving_before_the_drag_after_release_keeps_it() {
        for phase in [PREPARING, PRESSED] {
            let mut s = after(phase);
            assert_eq!(run(&mut s, &[Release, Leave]), [Freeze]);
            assert!(s.active() && s.frozen());
        }
    }

    #[test]
    fn leaving_with_the_button_held_cancels() {
        let mut s = after(PREPARING);
        assert_eq!(s.step(Leave), [CancelSource, CancelFiles, Discard]);
        assert_idle(&mut s);

        let mut s = after(PRESSED);
        assert_eq!(s.step(Leave), [Escape, Lift, CancelSource, CancelFiles, Discard]);
        assert_idle(&mut s);

        let mut s = after(DRAGGING);
        assert_eq!(s.step(Leave), [Escape, CancelSource, Lift, CancelFiles, Discard]);
        assert_idle(&mut s);
    }

    #[test]
    fn cancel_while_preparing() {
        let mut s = after(PREPARING);
        assert_eq!(s.step(Cancel), [CancelSource, CancelFiles, Discard]);
        assert_idle(&mut s);
    }

    #[test]
    fn cancel_after_an_early_release_frees_the_cursor() {
        let mut s = after(PREPARING);
        assert_eq!(run(&mut s, &[Release, Release, Cancel]), [Freeze, Thaw, CancelSource, CancelFiles, Discard]);
        assert_idle(&mut s);
        let mut s = after(PRESSED);
        let actions = run(&mut s, &[Release, Cancel]);
        assert_eq!(actions, [Freeze, Thaw, Escape, Lift, CancelSource, CancelFiles, Discard]);
        assert_idle(&mut s);
    }

    #[test]
    fn cancel_while_pressed() {
        let mut s = after(PRESSED);
        assert_eq!(s.step(Cancel), [Escape, Lift, CancelSource, CancelFiles, Discard]);
        assert_idle(&mut s);
    }

    #[test]
    fn cancel_while_dragging() {
        let mut s = after(DRAGGING);
        assert_eq!(s.step(Cancel), [Escape, CancelSource, Lift, CancelFiles, Discard]);
        assert_idle(&mut s);
    }

    #[test]
    fn lost_while_frozen_frees_the_cursor() {
        let mut s = after(WAITING);
        assert_eq!(s.step(Cancel), [Thaw, Escape, CancelSource, Lift, CancelFiles, Discard]);
        assert_idle(&mut s);
    }

    #[test]
    fn a_drag_that_ends_by_itself_while_dragging_is_dropped_from_the_books() {
        for dropped in [false, true] {
            let mut s = after(DRAGGING);
            assert_eq!(s.step(Ended { dropped }), [Lift, CancelFiles, Discard]);
            assert_idle(&mut s);
        }
    }

    #[test]
    fn a_drag_that_ends_while_frozen_frees_the_cursor() {
        for dropped in [false, true] {
            let mut s = after(WAITING);
            assert_eq!(s.step(Ended { dropped }), [Thaw, Lift, CancelFiles, Discard]);
            assert_idle(&mut s);
        }
    }

    #[test]
    fn a_finished_drop_keeps_the_stage() {
        let mut s = after(FINISHING);
        assert_eq!(s.step(Ended { dropped: true }), []);
        assert_idle(&mut s);
    }

    #[test]
    fn a_refused_drop_discards_the_stage() {
        let mut s = after(FINISHING);
        assert_eq!(s.step(Ended { dropped: false }), [Discard]);
        assert_idle(&mut s);
    }

    #[test]
    fn anything_else_does_nothing() {
        let ended = Ended { dropped: false };
        let cases: [(&[Input], &[Input]); 6] = [
            (&[], &[SourceReady, Began, Release, FilesReady, Leave, Cancel, ended]),
            (PREPARING, &[Began, ended]),
            (PRESSED, &[SourceReady, ended]),
            (DRAGGING, &[Start, SourceReady, Began]),
            (WAITING, &[Start, SourceReady, Began, Release]),
            (FINISHING, &[SourceReady, Began, Release, FilesReady, Leave, Cancel]),
        ];
        for (phase, inputs) in cases {
            for &input in inputs {
                let mut s = after(phase);
                let before = (s.active(), s.frozen());
                assert_eq!(s.step(input), [], "{input:?} after {phase:?}");
                assert_eq!((s.active(), s.frozen()), before, "{input:?} after {phase:?}");
            }
        }
    }

    #[test]
    fn release_before_anything_is_ready_still_drops_after_the_files() {
        let mut s = DragState::default();
        let actions = run(&mut s, &[Start, Release, SourceReady, Began]);
        assert_eq!(actions, [ShowSource, Freeze, Press, Place, Freeze]);
        assert!(s.active() && s.frozen());
        assert_eq!(run(&mut s, &[FilesReady]), [Thaw, Lift]);
    }

    #[test]
    fn a_second_start_is_ignored() {
        for phase in [PREPARING, PRESSED, DRAGGING, WAITING] {
            let mut s = after(phase);
            let frozen = s.frozen();
            assert_eq!(s.step(Start), []);
            assert!(s.active());
            assert_eq!(s.frozen(), frozen);
        }
    }

    #[test]
    fn a_start_while_finishing_begins_a_new_drag() {
        let mut s = after(FINISHING);
        assert!(!s.active());
        assert_eq!(s.step(Start), [ShowSource]);
        assert!(s.active() && !s.frozen());
        // Neither the release nor the files of the last drag count for this one.
        assert_eq!(run(&mut s, &[SourceReady, Began]), [Press, Place]);
        assert_eq!(s.step(Release), [Freeze]);
    }

    #[test]
    fn a_cancelled_drag_leaves_nothing_for_the_next() {
        let mut s = after(&[Start, Release, FilesReady, Cancel]);
        assert_eq!(run(&mut s, &[Start, SourceReady, Began]), [ShowSource, Press, Place]);
        assert_eq!(s.step(Release), [Freeze]);
    }

    #[test]
    fn every_step_ahead_is_another_turn() {
        let mut s = DragState::default();
        let mut turns = vec![s.turn()];
        for input in [Start, SourceReady, Began, Release, FilesReady, Start, Cancel, Start] {
            s.step(input);
            assert!(!turns.contains(&s.turn()), "{input:?}");
            turns.push(s.turn());
        }
        // What does not move the drag on leaves the turn.
        s.step(Release);
        assert_eq!(turns.last(), Some(&s.turn()));
        assert_eq!(s.turn().0, 3, "the third drag");
    }

    #[test]
    fn crossing_probes_only_with_the_left_button() {
        let start = Instant::now();
        let after = |ms| start + Duration::from_millis(ms);
        assert_eq!(crossing(false, None, start), Crossing::Cross);
        let until = start + PROBE_WAIT;
        assert_eq!(crossing(false, Some(until), after(1)), Crossing::Cross);
        assert_eq!(crossing(true, None, start), Crossing::Probe);
        assert_eq!(crossing(true, Some(until), start), Crossing::Wait);
        assert_eq!(crossing(true, Some(until), after(399)), Crossing::Wait);
        assert_eq!(crossing(true, Some(until), after(400)), Crossing::Cross);
    }
}

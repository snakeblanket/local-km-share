//! The receiving side of drag-and-drop: carries out what `DragState` decides.
//!
//! Steps come from many threads (network, input hook, sharing, timer). One lock covers a step
//! and the queuing of what it asks for, so the job thread injects in the order of the steps.
//! What goes to the sharing is sent within the step, except that the drag window is cancelled
//! by the job thread, after the Esc and before the button goes up.
//!
//! The files may also be pulled back here by this machine's own mouse, whose button is still
//! held: its press was swallowed while the other machine was controlled, so the system knows of
//! none, and the drag gets an injected one as always. Its release is swallowed too (`let_go`).
//! The system moves the cursor then, except while it is held (`own_input`).
//!
//! Locks are taken in the order hook, drag, cursor.

use crate::dragstate::{Action, DragState, Input, Phase, Turn};
use crate::input::{modifier_bit, Button, RawEvent};
use crate::protocol::DragItem;
use crate::share::{DragOut, Share, ShareCmd};
use log::{info, warn};
use std::collections::HashSet;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const VK_ESCAPE: u16 = 0x1B;

/// After the OS drag began, before the button may go up (or Esc down): it could be missed.
const SETTLE: Duration = Duration::from_millis(150);
/// How long the drag window may take to come up, and a press on it to become a drag.
const PATIENCE: Duration = Duration::from_secs(2);
/// How long `flush` waits for the job thread.
const FLUSH_WAIT: Duration = Duration::from_secs(1);

/// Work for the job thread. The hook thread must not do it itself (injecting from inside a
/// low-level hook can stall it past the OS timeout).
pub enum Job {
    ReleaseInjected,
    /// Give up on the files probe number this asked about (`Peer::give_up`).
    GiveUp(u64),
    /// Not before `after`.
    Drag {
        action: Action,
        after: Option<Instant>,
    },
    /// Remove the window of this drag, unless a newer drag has replaced it.
    Hide(u64),
    /// Cancel the drag if it is still at this turn after `PATIENCE`.
    Watch(Turn),
    Flush(Sender<()>),
}

/// What the job thread has the engine inject.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Injection {
    ReleaseInjected,
    GiveUp(u64),
    /// `Press`, `Lift`, `Escape` or `Thaw`.
    Drag(Action),
    /// Moves the cursor there.
    Place(i32, i32),
    /// The same while this machine's mouse moves on, which is measured from there until `Thaw`.
    PlaceHeld(i32, i32),
    /// Pins the cursor, which is there.
    Freeze(i32, i32),
}

/// The cursor as the other machine moves it.
#[derive(Default)]
pub struct Cursor {
    pub at: (i32, i32),
    /// Set while the cursor stays put: until the OS drag began, as it starts at the cursor, and
    /// from the release until the injected button is up. Meanwhile `at` moves alone, so that it
    /// can still leave the screen.
    pub hold: Option<Hold>,
}

#[derive(Clone, Copy)]
pub struct Hold {
    /// Where the button was released; the drop is made there.
    pub spot: (i32, i32),
    /// Where the cursor is.
    now: (i32, i32),
}

/// What a drag swallowed the press of: the rest of that press is swallowed too.
#[derive(Default)]
struct Muted {
    buttons: HashSet<Button>,
    escape: bool,
}

impl Muted {
    fn mute(&mut self, ev: &RawEvent) {
        match *ev {
            RawEvent::Button { button, .. } => {
                self.buttons.insert(button);
            }
            RawEvent::Key { vk: VK_ESCAPE, .. } => self.escape = true,
            _ => {}
        }
    }

    fn takes(&mut self, ev: &RawEvent) -> bool {
        match *ev {
            RawEvent::Button { button, down } => self.buttons.remove(&button) && !down,
            // Down again: auto-repeat.
            RawEvent::Key { vk: VK_ESCAPE, down } => {
                let muted = self.escape;
                self.escape &= down;
                muted
            }
            _ => false,
        }
    }
}

#[derive(Default)]
struct Drag {
    state: DragState,
    /// For `Action::ShowSource`.
    items: Vec<DragItem>,
    /// `DragStart`s not followed whose `DragCancel` is still to come.
    ignored: u32,
    began: Option<Instant>,
    /// Lifts queued and not yet injected.
    lifts: u32,
    /// A desktop switch cancelled a drag: the desktop left did not see its Esc and release.
    unseen: bool,
    /// Why the drag is given up, if the user is to be told (as in `BatchResult::Failed`).
    failure: Option<&'static str>,
    from_peer: Muted,
    local: Muted,
    /// Pulled back here: this machine's own mouse drags.
    own: bool,
    /// `own`: a `Place` is queued. Until it is done the system must not move the cursor.
    placing: bool,
}

impl Drag {
    /// The left button belongs to a drag, or is about to be let go by one.
    fn busy(&self) -> bool {
        self.state.active() || self.lifts > 0
    }

    /// The cursor must not move, whatever is still queued.
    fn keeps_cursor(&self) -> bool {
        self.state.active() && self.state.turn().1 != Phase::Dragging
    }
}

/// What a drag makes of input on this machine.
#[derive(Debug, PartialEq)]
pub enum Local {
    Pass,
    Swallow,
    /// Swallow it, and this machine takes control back.
    TakeBack,
}

pub struct DragEngine {
    drag: Mutex<Drag>,
    cursor: Arc<Mutex<Cursor>>,
    share: Arc<dyn Share>,
    jobs: Sender<Job>,
    patience: Duration,
}

impl DragEngine {
    pub fn new(cursor: Arc<Mutex<Cursor>>, share: Arc<dyn Share>, jobs: Sender<Job>) -> DragEngine {
        DragEngine { drag: Mutex::default(), cursor, share, jobs, patience: PATIENCE }
    }

    pub fn step(&self, input: Input) {
        self.step_in(&mut self.drag.lock().unwrap(), input);
    }

    /// Never blocks: the hook thread gets here.
    fn step_in(&self, d: &mut Drag, input: Input) {
        if input == Input::Began && d.state.turn().1 == Phase::Pressed {
            d.began = Some(Instant::now());
        }
        let before = d.state.turn().1;
        let mut actions = d.state.step(input);
        if actions.is_empty() {
            return;
        }
        let turn = d.state.turn();
        if d.own {
            own_actions(&mut actions, before, d.state.active());
        }
        {
            let mut cursor = self.cursor.lock().unwrap();
            let at = cursor.at;
            if d.keeps_cursor() || turn.1 == Phase::Finishing {
                let hold = cursor.hold.get_or_insert(Hold { spot: at, now: at });
                if input == Input::Release {
                    hold.spot = at;
                }
            } else if turn.1 == Phase::Dragging {
                cursor.hold = None;
            }
        }
        let settled = d.began.map(|t| t + SETTLE);
        for action in actions {
            match action {
                Action::ShowSource => {
                    self.share.send(ShareCmd::DragShow { items: std::mem::take(&mut d.items) });
                    self.job(Job::Watch(turn));
                }
                Action::Press => {
                    self.job(Job::Drag { action, after: None });
                    self.job(Job::Watch(turn));
                }
                Action::Place | Action::Freeze => {
                    d.placing |= d.own && action == Action::Place;
                    self.job(Job::Drag { action, after: None });
                }
                Action::Thaw | Action::Escape => self.job(Job::Drag { action, after: settled }),
                Action::Lift => {
                    d.lifts += 1;
                    self.job(Job::Drag { action, after: settled });
                }
                Action::CancelSource => self.job(Job::Hide(turn.0)),
                // `Discard` always follows, and `DragDiscard` does both.
                Action::CancelFiles => {}
                Action::Discard => {
                    let reason = d.failure.take().unwrap_or("cancelled").into();
                    self.share.send(ShareCmd::DragDiscard { reason });
                }
            }
        }
        self.free_cursor(d);
    }

    /// Lets the cursor go on from where it is, once nothing needs it to stay.
    fn free_cursor(&self, d: &Drag) {
        if d.lifts > 0 || d.keeps_cursor() {
            return;
        }
        let mut cursor = self.cursor.lock().unwrap();
        if let Some(hold) = cursor.hold.take() {
            cursor.at = hold.now;
        }
    }

    fn job(&self, job: Job) {
        let _ = self.jobs.send(job);
    }

    /// `Msg::DragStart`. `allowed` is asked under the lock: whoever makes it false and then
    /// steps finds the drag either not started or there to end.
    pub fn start(&self, items: Vec<DragItem>, allowed: impl FnOnce() -> bool) {
        self.begin(items, None, allowed);
    }

    /// `Msg::DragStart` with control back here: this machine's mouse, at `at`, drags on, or drops
    /// there if it was `released` meanwhile. `allowed` as for `start`.
    pub fn pull(&self, items: Vec<DragItem>, at: (i32, i32), released: bool, allowed: impl FnOnce() -> bool) {
        self.begin(items, Some((at, released)), allowed);
    }

    fn begin(&self, items: Vec<DragItem>, own: Option<((i32, i32), bool)>, allowed: impl FnOnce() -> bool) {
        let mut d = self.drag.lock().unwrap();
        if !allowed() || d.state.active() {
            info!("dragged files ignored: no control here, or another drag is not over");
            d.ignored += 1;
            return;
        }
        d.ignored = 0;
        d.began = None;
        d.items = items;
        d.own = own.is_some();
        if let Some((at, _)) = own {
            *self.cursor.lock().unwrap() = Cursor { at, hold: None };
        } else {
            // The other machine holds the button, and we never pressed it for it.
            d.from_peer.mute(&RawEvent::Button { button: Button::Left, down: true });
        }
        self.step_in(&mut d, Input::Start);
        if own.is_some_and(|(_, released)| released) {
            self.step_in(&mut d, Input::Release);
        }
    }

    /// This machine's left button is up, and the system is not told: files it drags are dropped.
    pub fn let_go(&self) {
        let mut d = self.drag.lock().unwrap();
        if d.own {
            self.step_in(&mut d, Input::Release);
        }
    }

    /// Input here while this machine's mouse drags files pulled back: whether to swallow it.
    /// `None` without such a drag. `step` moves a point within the displays.
    pub fn own_input(&self, ev: &RawEvent, step: impl FnOnce((i32, i32), i32, i32) -> (i32, i32)) -> Option<bool> {
        let mut d = self.drag.lock().unwrap();
        if !d.own || !d.busy() {
            return None;
        }
        let holding = d.keeps_cursor() || d.placing || d.lifts > 0;
        let (active, frozen) = (d.state.active(), d.state.frozen());
        Some(match *ev {
            RawEvent::Move { x, y, dx, dy } => {
                let mut cursor = self.cursor.lock().unwrap();
                if !holding {
                    cursor.at = step((x, y), 0, 0);
                } else if active && !frozen {
                    cursor.at = step(cursor.at, dx, dy);
                }
                holding
            }
            RawEvent::Scroll { .. } => holding,
            // The left button is down already, unless it was let go: a click gives up the wait.
            RawEvent::Button { button, down: true } if holding || button == Button::Left => {
                d.local.mute(ev);
                self.step_in(&mut d, Input::Cancel);
                true
            }
            // The Esc that ends the drag is injected, so that it comes before the release.
            RawEvent::Key { vk: VK_ESCAPE, down: true } if active => {
                d.local.mute(ev);
                self.step_in(&mut d, Input::Cancel);
                true
            }
            _ => false,
        })
    }

    /// `Msg::DragCancel`. It does not say which drag it is for.
    pub fn peer_cancel(&self) {
        let mut d = self.drag.lock().unwrap();
        if d.ignored > 0 {
            d.ignored -= 1;
        } else {
            self.step_in(&mut d, Input::Cancel);
        }
    }

    /// `Msg::EnterScreen`.
    pub fn entered(&self) {
        let mut d = self.drag.lock().unwrap();
        // It let go of its keys when it left; the release did not come here.
        d.from_peer.escape = false;
        // A drag still held had left without our hearing of it.
        self.step_in(&mut d, Input::Leave);
    }

    pub fn disconnected(&self) {
        let mut d = self.drag.lock().unwrap();
        d.ignored = 0;
        self.step_in(&mut d, Input::Cancel);
    }

    /// The input desktop changed. What is injected now reaches only the new one, so the end of
    /// a drag cut off by it is injected once more at the next change.
    pub fn desktop_changed(&self) {
        let mut d = self.drag.lock().unwrap();
        d.local = Muted::default(); // the releases may have been missed
        let lifts = d.lifts;
        self.step_in(&mut d, Input::Cancel);
        if d.lifts > lifts {
            d.unseen = true;
        } else if std::mem::take(&mut d.unseen) {
            d.lifts += 1;
            self.job(Job::Drag { action: Action::Escape, after: None });
            self.job(Job::Drag { action: Action::Lift, after: None });
        }
    }

    pub fn share_out(&self, out: DragOut) {
        if let Some(input) = drag_input(out) {
            self.step(input);
        }
    }

    pub fn busy(&self) -> bool {
        self.drag.lock().unwrap().busy()
    }

    /// Whether the drag takes this button of the other machine: it is then not injected.
    pub fn peer_button(&self, button: Button, down: bool) -> bool {
        let mut d = self.drag.lock().unwrap();
        let ev = RawEvent::Button { button, down };
        if let Some(input) = drag_takes_button(d.state.active(), d.state.frozen(), button, down) {
            if down {
                d.from_peer.mute(&ev);
            } else {
                d.from_peer.takes(&ev);
            }
            self.step_in(&mut d, input);
            return true;
        }
        if button == Button::Left && down && d.busy() {
            d.from_peer.mute(&ev); // no second press over the drag's own
            return true;
        }
        d.from_peer.takes(&ev)
    }

    /// Like `peer_button`, for a key.
    pub fn peer_key(&self, vk: u16, down: bool) -> bool {
        let mut d = self.drag.lock().unwrap();
        let ev = RawEvent::Key { vk, down };
        if d.from_peer.takes(&ev) {
            return true;
        }
        if vk == VK_ESCAPE && down && d.state.frozen() {
            d.from_peer.mute(&ev);
            self.step_in(&mut d, Input::Cancel);
            return true;
        }
        false
    }

    /// Whether `ev`, from this machine, is the rest of a press that was swallowed.
    pub fn local_muted(&self, ev: &RawEvent) -> bool {
        self.drag.lock().unwrap().local.takes(ev)
    }

    /// `pressed`: the buttons whose press went through on this machine.
    pub fn local(&self, ev: &RawEvent, pressed: &mut HashSet<Button>) -> Local {
        let mut d = self.drag.lock().unwrap();
        let hold = self.cursor.lock().unwrap().hold.is_some();
        // Not before the release: until then local input takes control back, as without a drag.
        let holding = d.state.frozen() || (hold && d.lifts > 0);
        match *ev {
            RawEvent::Move { .. } | RawEvent::Scroll { .. } if holding => Local::Swallow,
            // Even before the drag is frozen: this press and its release would end up in it.
            RawEvent::Button { down: true, .. } if d.busy() => {
                d.local.mute(ev);
                self.step_in(&mut d, Input::Cancel);
                if holding {
                    Local::Swallow
                } else {
                    Local::TakeBack
                }
            }
            // It would drop the files; the drag's own release does for both. Before the press
            // there may be no such release, and nothing to drop.
            RawEvent::Button { button: Button::Left, down: false }
                if d.lifts > 0 || (d.state.active() && d.state.turn().1 != Phase::Preparing) =>
            {
                pressed.remove(&Button::Left);
                Local::Swallow
            }
            RawEvent::Button { button, down: false } if holding => {
                // A release must get through where the press did, or the button stays stuck.
                if pressed.remove(&button) {
                    Local::Pass
                } else {
                    Local::Swallow
                }
            }
            RawEvent::Key { vk: VK_ESCAPE, down: true } if d.state.frozen() => {
                d.local.mute(ev);
                self.step_in(&mut d, Input::Cancel);
                Local::Swallow
            }
            // With Ctrl or Alt down Windows takes the Esc still to be injected for a shortcut.
            // `HookState::mods` has the key, so the hotkey works; the system sees its auto-repeat.
            RawEvent::Key { vk, down: true } if modifier_bit(vk) != 0 && d.busy() && !d.state.frozen() => {
                Local::TakeBack
            }
            _ => Local::Pass,
        }
    }

    /// Waits until the job thread has done everything queued so far.
    pub fn flush(&self) {
        let (tx, rx) = mpsc::channel();
        self.job(Job::Flush(tx));
        if rx.recv_timeout(FLUSH_WAIT) == Err(RecvTimeoutError::Timeout) {
            warn!("keys or buttons may still be held: the job thread does not answer");
        }
    }

    /// The job thread.
    pub fn work(&self, jobs: Receiver<Job>, inject: impl Fn(Injection)) {
        // Arming it again means the drag is past the turn it was armed for: one is enough.
        let mut watch: Option<(Instant, Turn)> = None;
        loop {
            let job = match watch {
                None => jobs.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some((until, _)) => jobs.recv_timeout(until.saturating_duration_since(Instant::now())),
            };
            match job {
                Ok(Job::ReleaseInjected) => inject(Injection::ReleaseInjected),
                Ok(Job::GiveUp(probe)) => inject(Injection::GiveUp(probe)),
                Ok(Job::Drag { action, after }) => {
                    if let Some(after) = after {
                        thread::sleep(after.saturating_duration_since(Instant::now()));
                    }
                    match action {
                        Action::Place => self.place(&inject),
                        Action::Freeze => {
                            let hold = self.cursor.lock().unwrap().hold;
                            if let Some(Hold { now: (x, y), .. }) = hold {
                                inject(Injection::Freeze(x, y));
                            }
                        }
                        _ => inject(Injection::Drag(action)),
                    }
                    if action == Action::Lift {
                        self.lifted();
                    }
                }
                Ok(Job::Hide(drag)) => self.hide(drag),
                Ok(Job::Watch(turn)) => watch = Some((Instant::now() + self.patience, turn)),
                Ok(Job::Flush(done)) => {
                    let _ = done.send(());
                }
                Err(RecvTimeoutError::Timeout) => {
                    if let Some((_, turn)) = watch.take() {
                        self.expire(turn);
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn place(&self, inject: &impl Fn(Injection)) {
        let target = || {
            let mut cursor = self.cursor.lock().unwrap();
            let at = cursor.at;
            cursor.hold.as_mut().map_or(at, |hold| {
                hold.now = hold.spot;
                hold.spot
            })
        };
        // Not injected under the lock, which the hook takes. So a motion may come in between,
        // and this would undo it: then again.
        let own = self.drag.lock().unwrap().own;
        let mut to = target();
        loop {
            inject(if own { Injection::PlaceHeld(to.0, to.1) } else { Injection::Place(to.0, to.1) });
            // Held over both, so that no move is left out between them.
            let mut d = self.drag.lock().unwrap();
            match target() {
                now if now == to => {
                    // Not before: moves are still added up. This injects nothing.
                    if own {
                        inject(Injection::Drag(Action::Thaw));
                    }
                    d.placing = false;
                    return;
                }
                now => to = now,
            }
        }
    }

    /// The button is up.
    fn lifted(&self) {
        let mut d = self.drag.lock().unwrap();
        d.lifts = d.lifts.saturating_sub(1);
        self.free_cursor(&d);
    }

    fn hide(&self, drag: u64) {
        // Held while sending: a newer drag's window cannot come up in between.
        let d = self.drag.lock().unwrap();
        if d.state.turn().0 == drag {
            self.share.send(ShareCmd::DragHide);
        }
    }

    fn expire(&self, turn: Turn) {
        let mut d = self.drag.lock().unwrap();
        if d.state.turn() == turn {
            warn!("the drag did not start in time: cancelled");
            d.failure = Some("timeout");
            self.step_in(&mut d, Input::Cancel);
        }
    }
}

/// What a drag by this machine's own mouse needs beside the `actions` of any drag. `before`: the
/// phase it was in; `active`: it goes on.
fn own_actions(actions: &mut Vec<Action>, before: Phase, active: bool) {
    if actions[0] == Action::ShowSource {
        // Pinned under the window. Placed first: a press goes where the last injected move went.
        actions.splice(0..0, [Action::Place, Action::Freeze]);
    } else if before == Phase::Dragging {
        // The system has moved the cursor since, and the release must be where it is now.
        actions.insert(0, Action::Place);
    } else if !active && !actions.contains(&Action::Thaw) {
        actions.insert(0, Action::Thaw);
    }
}

fn drag_input(out: DragOut) -> Option<Input> {
    Some(match out {
        DragOut::Dragging(..) | DragOut::Listed(_) | DragOut::Probed(..) => return None, // of the sending side
        DragOut::Ready => Input::SourceReady,
        DragOut::Began => Input::Began,
        DragOut::Ended { dropped } => Input::Ended { dropped },
        DragOut::Files { ok: true } => Input::FilesReady,
        DragOut::Files { ok: false } => Input::Cancel,
    })
}

/// What a button of the other machine means to the drag; such a button is not injected.
fn drag_takes_button(active: bool, frozen: bool, button: Button, down: bool) -> Option<Input> {
    match (button, down) {
        (Button::Left, false) if active => Some(Input::Release),
        (_, true) if frozen => Some(Input::Cancel),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Input::*;

    /// What reached the sharing and what was injected, in one order.
    type Log = Arc<Mutex<Vec<String>>>;

    struct FakeShare(Log);

    impl Share for FakeShare {
        fn send(&self, cmd: ShareCmd) {
            let name = match cmd {
                ShareCmd::DragShow { items } => format!("show {}", items.len()),
                ShareCmd::DragHide => "hide".into(),
                ShareCmd::DragDiscard { reason } if reason == "cancelled" => "discard".into(),
                ShareCmd::DragDiscard { reason } => format!("discard {reason}"),
                other => format!("{other:?}"),
            };
            self.0.lock().unwrap().push(name);
        }
    }

    struct Rig {
        engine: Arc<DragEngine>,
        cursor: Arc<Mutex<Cursor>>,
        log: Log,
        jobs: Option<Receiver<Job>>,
    }

    const LEFT: Button = Button::Left;
    const FROZEN: &[Input] = &[SourceReady, Began, Release];

    fn button(button: Button, down: bool) -> RawEvent {
        RawEvent::Button { button, down }
    }

    impl Rig {
        fn new() -> Rig {
            Rig::with_patience(PATIENCE)
        }

        fn with_patience(patience: Duration) -> Rig {
            let (tx, rx) = mpsc::channel();
            let (log, cursor) = (Log::default(), Arc::new(Mutex::new(Cursor { at: (5, 5), hold: None })));
            let mut engine = DragEngine::new(cursor.clone(), Arc::new(FakeShare(log.clone())), tx);
            engine.patience = patience;
            Rig { engine: Arc::new(engine), cursor, log, jobs: Some(rx) }
        }

        /// Starts a drag and takes it through `inputs`.
        fn drag(&self, inputs: &[Input]) {
            self.engine.start(vec![DragItem { name: "a".into(), dir: false }], || true);
            inputs.iter().for_each(|&i| self.engine.step(i));
        }

        /// Starts the job thread.
        fn work(&mut self) {
            let (engine, log, jobs) = (self.engine.clone(), self.log.clone(), self.jobs.take().unwrap());
            thread::spawn(move || {
                engine.work(jobs, |i| {
                    let name = match i {
                        Injection::ReleaseInjected => "release".into(),
                        Injection::GiveUp(probe) => format!("give up {probe}"),
                        Injection::Drag(a) => format!("{a:?}"),
                        Injection::Place(x, y) => format!("Place {x},{y}"),
                        Injection::PlaceHeld(x, y) => format!("PlaceHeld {x},{y}"),
                        Injection::Freeze(x, y) => format!("Freeze {x},{y}"),
                    };
                    log.lock().unwrap().push(name);
                })
            });
        }

        /// Everything so far, once the job thread is done.
        fn log(&mut self) -> Vec<String> {
            if self.jobs.is_some() {
                self.work();
            }
            self.engine.flush();
            std::mem::take(&mut *self.log.lock().unwrap())
        }

        fn frozen(&self) -> bool {
            self.engine.drag.lock().unwrap().state.frozen()
        }
    }

    #[test]
    fn a_button_belongs_to_the_drag_only_while_it_is_active() {
        assert_eq!(drag_takes_button(false, false, Button::Left, false), None);
        assert_eq!(drag_takes_button(true, false, Button::Left, false), Some(Release));
        assert_eq!(drag_takes_button(true, true, Button::Right, true), Some(Cancel));
        assert_eq!(drag_takes_button(true, true, Button::Left, true), Some(Cancel));
        assert_eq!(drag_takes_button(true, false, Button::Right, true), None);
        assert_eq!(drag_takes_button(true, true, Button::Right, false), None);
    }

    #[test]
    fn what_the_sharing_says_becomes_a_step() {
        assert_eq!(drag_input(DragOut::Probed(1, crate::share::Found::Nothing)), None);
        assert_eq!(drag_input(DragOut::Ready), Some(SourceReady));
        assert_eq!(drag_input(DragOut::Began), Some(Began));
        assert_eq!(drag_input(DragOut::Ended { dropped: true }), Some(Ended { dropped: true }));
        assert_eq!(drag_input(DragOut::Files { ok: true }), Some(FilesReady));
        assert_eq!(drag_input(DragOut::Files { ok: false }), Some(Cancel));
    }

    #[test]
    fn a_drop_after_the_wait() {
        let mut r = Rig::new();
        r.drag(FROZEN);
        r.engine.step(FilesReady);
        assert_eq!(r.log(), ["show 1", "Press", "Place 5,5", "Freeze 5,5", "Thaw", "Lift"]);
        assert!(!r.engine.busy());
    }

    #[test]
    fn the_button_goes_up_only_after_the_press_and_escape() {
        let mut r = Rig::new();
        r.drag(&[SourceReady]);
        r.engine.step(Leave);
        r.engine.job(Job::ReleaseInjected);
        // The sharing hears of the discard at once, of the window only after the Esc.
        assert_eq!(r.log(), ["show 1", "discard", "Press", "Escape", "hide", "Lift", "release"]);
    }

    #[test]
    fn nothing_is_let_go_right_after_the_drag_began() {
        for (last, first) in [(FilesReady, "Lift"), (Cancel, "Escape")] {
            let mut r = Rig::new();
            r.drag(&[SourceReady, Began]);
            let began = Instant::now();
            r.engine.step(last);
            r.engine.step(Release);
            assert!(r.log().contains(&first.to_string()));
            assert!(began.elapsed() >= SETTLE - Duration::from_millis(20), "{first}");
        }
    }

    #[test]
    fn a_window_is_not_hidden_once_a_newer_drag_shows_its_own() {
        let mut r = Rig::new();
        r.drag(&[Cancel]);
        r.drag(&[]);
        assert_eq!(r.log(), ["show 1", "discard", "show 1"]);
        // Nor when the drag was running: its Esc and release still come.
        let mut r = Rig::new();
        r.drag(&[SourceReady, Began, Cancel]);
        r.drag(&[]);
        assert_eq!(r.log(), ["show 1", "discard", "show 1", "Press", "Place 5,5", "Escape", "Lift"]);
    }

    #[test]
    fn a_drag_that_does_not_get_on_is_cancelled() {
        let mut r = Rig::with_patience(Duration::from_millis(60));
        r.work();
        r.drag(&[]);
        thread::sleep(Duration::from_millis(300));
        assert_eq!(r.log(), ["show 1", "discard timeout", "hide"]);
        r.drag(&[SourceReady]);
        thread::sleep(Duration::from_millis(300));
        assert_eq!(r.log(), ["show 1", "Press", "discard timeout", "Escape", "hide", "Lift"]);
        // One that got on in time is left alone.
        r.drag(&[SourceReady, Began]);
        thread::sleep(Duration::from_millis(300));
        assert_eq!(r.log(), ["show 1", "Press", "Place 5,5"]);
        assert!(r.engine.busy());
    }

    #[test]
    fn an_old_timer_does_not_touch_a_later_drag() {
        let mut r = Rig::new();
        r.drag(&[]);
        let old = r.engine.drag.lock().unwrap().state.turn();
        r.engine.step(Cancel);
        r.drag(&[]);
        r.engine.expire(old);
        assert!(r.engine.busy());
        assert_eq!(r.log(), ["show 1", "discard", "show 1"]);
    }

    #[test]
    fn a_drag_starts_only_where_allowed() {
        let mut r = Rig::new();
        r.engine.start(vec![], || false);
        assert!(!r.engine.busy());
        assert!(r.log().is_empty());
    }

    #[test]
    fn the_cancel_of_an_ignored_drag_spares_the_one_that_waits() {
        let r = Rig::new();
        r.drag(FROZEN);
        r.drag(&[]);
        r.engine.peer_cancel();
        assert!(r.frozen());
        r.engine.peer_cancel();
        assert!(!r.frozen());
    }

    #[test]
    fn the_peers_left_button_is_the_drags_from_start_to_finish() {
        let mut r = Rig::new();
        r.drag(&[SourceReady, Began]);
        assert!(r.engine.peer_button(LEFT, true), "no second press");
        assert!(!r.engine.peer_button(Button::Right, true));
        assert!(!r.engine.peer_button(Button::Right, false));
        assert!(r.engine.peer_button(LEFT, false));
        assert!(r.frozen());
        r.engine.step(FilesReady);
        // The button is not up yet: a new press would be let go by the drag's release.
        assert!(r.engine.peer_button(LEFT, true));
        assert!(r.engine.peer_button(LEFT, false));
        r.log();
        assert!(!r.engine.peer_button(LEFT, true));
        assert!(!r.engine.peer_button(LEFT, false));
    }

    #[test]
    fn the_release_after_a_cancelled_drag_is_not_injected() {
        let r = Rig::new();
        r.drag(&[SourceReady, Began, Cancel]);
        assert!(r.engine.peer_button(LEFT, false), "it could overtake the Esc");
        assert!(!r.engine.peer_button(LEFT, false));
    }

    #[test]
    fn a_click_or_escape_of_the_peer_gives_up_the_wait() {
        let r = Rig::new();
        r.drag(FROZEN);
        assert!(r.engine.peer_button(Button::Right, true));
        assert!(!r.frozen());
        assert!(r.engine.peer_button(Button::Right, false));

        r.drag(FROZEN);
        assert!(!r.engine.peer_key(0x41, true));
        assert!(r.frozen());
        assert!(r.engine.peer_key(VK_ESCAPE, true));
        assert!(!r.frozen());
        assert!(r.engine.peer_key(VK_ESCAPE, true), "auto-repeat");
        assert!(r.engine.peer_key(VK_ESCAPE, false));
        assert!(!r.engine.peer_key(VK_ESCAPE, true));
    }

    #[test]
    fn local_input_while_the_cursor_is_held() {
        let moved = RawEvent::Move { x: 1, y: 1, dx: 9, dy: 9 };
        let mut r = Rig::new();
        let mut pressed = HashSet::from([LEFT, Button::Middle]);
        assert_eq!(r.engine.local(&moved, &mut pressed), Local::Pass);
        r.drag(FROZEN);
        assert_eq!(r.engine.local(&moved, &mut pressed), Local::Swallow);
        assert_eq!(r.engine.local(&RawEvent::Key { vk: 0x41, down: true }, &mut pressed), Local::Pass);
        assert_eq!(r.engine.local(&button(LEFT, false), &mut pressed), Local::Swallow, "would drop the files");
        assert_eq!(r.engine.local(&button(Button::Middle, false), &mut pressed), Local::Pass);
        assert!(pressed.is_empty() && r.frozen());
        assert_eq!(r.engine.local(&button(LEFT, true), &mut pressed), Local::Swallow);
        assert!(!r.frozen());
        assert!(r.engine.local_muted(&button(LEFT, false)), "it could overtake the Esc");
        assert_eq!(
            r.log(),
            ["show 1", "discard", "Press", "Place 5,5", "Freeze 5,5", "Thaw", "Escape", "hide", "Lift"]
        );
        assert_eq!(r.engine.local(&moved, &mut pressed), Local::Pass);

        r.drag(FROZEN);
        let escape = |down| RawEvent::Key { vk: VK_ESCAPE, down };
        assert_eq!(r.engine.local(&escape(true), &mut pressed), Local::Swallow);
        assert!(!r.frozen());
        assert!(r.engine.local_muted(&escape(false)));
        assert!(!r.engine.local_muted(&escape(true)));
    }

    #[test]
    fn a_local_click_ends_a_drag_that_is_not_frozen() {
        let r = Rig::new();
        r.drag(&[SourceReady, Began]);
        assert_eq!(r.engine.local(&button(LEFT, true), &mut HashSet::new()), Local::TakeBack);
        assert!(!r.engine.drag.lock().unwrap().state.active());
    }

    #[test]
    fn the_cursor_stays_until_the_button_is_up() {
        let mut r = Rig::new();
        r.drag(FROZEN);
        r.cursor.lock().unwrap().at = (90, 90);
        r.engine.step(FilesReady);
        assert!(r.cursor.lock().unwrap().hold.is_some());
        r.log();
        let c = r.cursor.lock().unwrap();
        assert_eq!(c.at, (5, 5));
        assert!(c.hold.is_none());
    }

    #[test]
    fn the_cursor_waits_at_the_window_until_the_drag_began() {
        let mut r = Rig::new();
        r.drag(&[SourceReady]);
        assert!(r.cursor.lock().unwrap().hold.is_some());
        r.cursor.lock().unwrap().at = (40, 40);
        r.engine.step(Began);
        assert!(r.cursor.lock().unwrap().hold.is_none());
        assert_eq!(r.log(), ["show 1", "Press", "Place 40,40"]);
        assert_eq!(r.cursor.lock().unwrap().at, (40, 40));
    }

    #[test]
    fn an_early_release_drops_where_it_was_made() {
        let mut r = Rig::new();
        r.drag(&[SourceReady]);
        r.cursor.lock().unwrap().at = (40, 40);
        assert!(r.engine.peer_button(LEFT, false));
        r.cursor.lock().unwrap().at = (90, 90);
        r.engine.step(Leave);
        assert!(r.frozen());
        r.engine.step(Began);
        r.engine.step(FilesReady);
        assert_eq!(r.log(), ["show 1", "Press", "Freeze 5,5", "Place 40,40", "Freeze 40,40", "Thaw", "Lift"]);
        assert_eq!(r.cursor.lock().unwrap().at, (40, 40));
    }

    #[test]
    fn a_click_after_an_early_release_cancels() {
        for inputs in [&[][..], &[SourceReady]] {
            let mut r = Rig::new();
            r.drag(inputs);
            r.cursor.lock().unwrap().at = (40, 40);
            r.engine.step(Release);
            assert!(r.engine.peer_button(LEFT, true));
            assert!(r.log().contains(&"Thaw".to_string()));
            assert!(!r.engine.busy());
            // The cursor never left the window.
            let c = r.cursor.lock().unwrap();
            assert_eq!(c.at, (5, 5));
            assert!(c.hold.is_none());
        }
    }

    #[test]
    fn local_input_before_the_drag_began() {
        let moved = RawEvent::Move { x: 1, y: 1, dx: 9, dy: 9 };
        let r = Rig::new();
        r.drag(&[]);
        let mut pressed = HashSet::new();
        assert_eq!(r.engine.local(&moved, &mut pressed), Local::Pass, "takes control back");
        assert_eq!(r.engine.local(&button(LEFT, false), &mut pressed), Local::Pass, "nothing pressed over it yet");
        r.engine.step(Release);
        assert_eq!(r.engine.local(&moved, &mut pressed), Local::Swallow);
    }

    #[test]
    fn a_local_left_release_does_not_end_the_drag() {
        let r = Rig::new();
        r.drag(&[SourceReady, Began]);
        let mut pressed = HashSet::from([LEFT]);
        assert_eq!(r.engine.local(&button(LEFT, false), &mut pressed), Local::Swallow);
        assert!(pressed.is_empty());
        assert_eq!(r.engine.local(&button(Button::Right, false), &mut pressed), Local::Pass);
    }

    #[test]
    fn a_modifier_pressed_here_does_not_reach_the_system_before_the_escape() {
        let ctrl = RawEvent::Key { vk: 0xA2, down: true };
        let mut r = Rig::new();
        let mut pressed = HashSet::new();
        r.drag(&[SourceReady, Began]);
        assert_eq!(r.engine.local(&ctrl, &mut pressed), Local::TakeBack);
        r.engine.step(Leave);
        assert_eq!(r.engine.local(&ctrl, &mut pressed), Local::TakeBack, "the Esc is still queued");
        r.log();
        assert_eq!(r.engine.local(&ctrl, &mut pressed), Local::Pass);
    }

    #[test]
    fn a_new_crossing_forgets_the_swallowed_escape() {
        let r = Rig::new();
        r.drag(FROZEN);
        assert!(r.engine.peer_key(VK_ESCAPE, true));
        r.engine.entered();
        assert!(!r.engine.peer_key(VK_ESCAPE, true));
    }

    #[test]
    fn a_drag_cut_off_by_a_desktop_switch_is_ended_on_both_desktops() {
        let mut r = Rig::new();
        r.drag(&[SourceReady, Began]);
        r.engine.desktop_changed();
        assert_eq!(r.log(), ["show 1", "discard", "Press", "Place 5,5", "Escape", "hide", "Lift"]);
        r.engine.desktop_changed();
        assert_eq!(r.log(), ["Escape", "Lift"]);
        r.engine.desktop_changed();
        assert!(r.log().is_empty());
    }

    #[test]
    fn steps_from_two_threads_are_injected_in_order() {
        for _ in 0..200 {
            let mut r = Rig::new();
            r.work();
            r.drag(&[]);
            thread::scope(|s| {
                s.spawn(|| r.engine.step(SourceReady));
                s.spawn(|| r.engine.step(Cancel));
            });
            let mut log = r.log();
            log.retain(|l| ["Press", "Escape", "Lift"].contains(&l.as_str()));
            assert!(log.is_empty() || log == ["Press", "Escape", "Lift"], "{log:?}");
        }
    }

    fn step(from: (i32, i32), dx: i32, dy: i32) -> (i32, i32) {
        (from.0 + dx, from.1 + dy)
    }

    impl Rig {
        /// Files pulled back here, by the mouse of this machine, taken through `inputs`.
        fn pull(&self, released: bool, inputs: &[Input]) {
            self.engine.pull(vec![DragItem { name: "a".into(), dir: false }], (7, 7), released, || true);
            inputs.iter().for_each(|&i| self.engine.step(i));
        }

        fn mouse(&self, ev: RawEvent) -> Option<bool> {
            self.engine.own_input(&ev, step)
        }

        fn at(&self) -> (i32, i32) {
            self.cursor.lock().unwrap().at
        }
    }

    fn moved(x: i32, y: i32, dx: i32, dy: i32) -> RawEvent {
        RawEvent::Move { x, y, dx, dy }
    }

    const ESC: RawEvent = RawEvent::Key { vk: VK_ESCAPE, down: true };

    #[test]
    fn files_pulled_back_are_dropped_where_this_machines_mouse_lets_go() {
        let mut r = Rig::new();
        r.pull(false, &[SourceReady]);
        assert_eq!(r.log(), ["show 1", "PlaceHeld 7,7", "Thaw", "Freeze 7,7", "Press"]);
        assert_eq!(r.mouse(moved(9, 9, 2, 2)), Some(true), "the window needs the cursor");
        assert_eq!(r.at(), (9, 9));
        r.engine.step(Began);
        assert_eq!(r.mouse(moved(8, 7, 1, 0)), Some(true), "not where the drag is yet");
        assert_eq!(r.log(), ["PlaceHeld 10,9", "Thaw"]);
        assert_eq!(r.mouse(moved(60, 61, 1, 1)), Some(false), "the system moves the drag");
        assert_eq!(r.at(), (60, 61));
        r.engine.step(FilesReady);
        r.engine.let_go();
        assert_eq!(r.log(), ["PlaceHeld 60,61", "Thaw", "Lift"]);
        assert_eq!(r.mouse(moved(61, 61, 1, 0)), None, "over");
    }

    #[test]
    fn let_go_before_the_files_came_the_cursor_waits_there() {
        let mut r = Rig::new();
        r.pull(false, &[SourceReady, Began]);
        r.log();
        r.mouse(moved(60, 61, 1, 1));
        r.engine.let_go();
        assert_eq!(r.mouse(moved(70, 70, 10, 9)), Some(true));
        assert_eq!(r.mouse(RawEvent::Scroll { sx: 0, sy: 1 }), Some(true));
        r.engine.step(FilesReady);
        assert_eq!(r.log(), ["PlaceHeld 60,61", "Thaw", "Freeze 60,61", "Thaw", "Lift"]);
        assert_eq!(r.at(), (60, 61));
    }

    #[test]
    fn let_go_before_the_pulled_drag_began_it_still_drops_after_the_files() {
        for early in [true, false] {
            let mut r = Rig::new();
            r.pull(early, &[]);
            if !early {
                r.mouse(moved(0, 0, 3, 0));
                r.engine.let_go();
            }
            r.mouse(moved(0, 0, 50, 0));
            [SourceReady, Began, FilesReady].iter().for_each(|&i| r.engine.step(i));
            let spot = if early { "7,7" } else { "10,7" };
            let log = r.log();
            assert_eq!(
                log[log.len() - 5..],
                [&format!("PlaceHeld {spot}"), "Thaw", &format!("Freeze {spot}"), "Thaw", "Lift"]
            );
        }
    }

    #[test]
    fn escape_here_cancels_pulled_files_at_any_time_before_any_release() {
        for inputs in [&[][..], &[SourceReady], &[SourceReady, Began], &[SourceReady, Began, Release]] {
            let mut r = Rig::new();
            r.pull(false, inputs);
            assert_eq!(r.mouse(ESC), Some(true), "{inputs:?}");
            assert!(r.engine.local_muted(&RawEvent::Key { vk: VK_ESCAPE, down: false }));
            r.engine.let_go();
            let log = r.log();
            assert!(log.contains(&"discard".into()), "{log:?}");
            // Whatever pinned the cursor is undone after it.
            let last = |what: &str| log.iter().rposition(|l| l.starts_with(what));
            assert!(last("Thaw") > last("Freeze"), "{log:?}");
            assert_eq!(last("Lift").is_some(), !inputs.is_empty(), "{log:?}");
            assert!(last("Lift") >= last("Escape") && last("Escape").is_some() == last("Lift").is_some(), "{log:?}");
            assert!(!r.engine.busy() && r.cursor.lock().unwrap().hold.is_none());
        }
    }

    #[test]
    fn a_lost_link_cancels_pulled_files_where_the_cursor_is() {
        let mut r = Rig::new();
        r.pull(false, &[SourceReady, Began]);
        r.log();
        r.mouse(moved(60, 61, 1, 1));
        r.engine.disconnected();
        assert_eq!(r.log(), ["discard", "PlaceHeld 60,61", "Thaw", "Escape", "hide", "Lift"]);
    }

    #[test]
    fn other_input_here_goes_on_beside_a_pulled_drag() {
        let mut r = Rig::new();
        r.pull(false, &[SourceReady, Began]);
        r.log();
        assert_eq!(r.mouse(button(Button::Right, true)), Some(false));
        assert_eq!(r.mouse(RawEvent::Key { vk: 0xA2, down: true }), Some(false));
        assert!(r.engine.busy());
        r.engine.let_go();
        assert_eq!(r.mouse(button(LEFT, true)), Some(true), "a click gives up the wait");
        assert!(!r.frozen());
        assert!(r.engine.local_muted(&button(LEFT, false)));
    }

    #[test]
    fn a_drag_of_the_other_machine_is_not_this_mouses() {
        let r = Rig::new();
        r.pull(false, &[Cancel]);
        r.drag(&[SourceReady, Began]);
        assert_eq!(r.mouse(moved(1, 1, 1, 1)), None);
        r.engine.let_go();
        assert!(!r.frozen());
        assert!(r.engine.peer_button(LEFT, false));
    }

    #[test]
    fn pulled_files_do_not_take_the_other_machines_next_release() {
        let mut r = Rig::new();
        r.pull(false, &[Cancel]);
        r.log();
        assert!(!r.engine.peer_button(LEFT, false));
    }
}

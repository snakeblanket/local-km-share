//! The Windows side of dragging files, on OLE.
//!
//! All windows and OLE calls belong to one STA thread. What `WinUi` is asked is queued for it,
//! and a message to its control window wakes it: `DoDragDrop` runs a loop of its own that takes
//! messages to windows, but not those to the thread. What must hold at once, that a window is
//! cancelled, is in `Turns`, which every step of a drag asks.

use super::turns::Turns;
use super::winparts::{hdrop, hdrop_paths, next, step, taken, Answer, Next};
use super::{DragUi, Reply, Seen, UiEvent};
use crate::platform;
use log::warn;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::mem::{size_of, ManuallyDrop};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ::windows::core::{implement, w, IUnknownImpl, Ref, Result, BOOL, HRESULT, PCWSTR};
use ::windows::Win32::Foundation::{
    COLORREF, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, DV_E_FORMATETC, E_NOTIMPL,
    E_OUTOFMEMORY, HINSTANCE, HWND, LPARAM, LRESULT, OLE_E_ADVISENOTSUPPORTED, POINT, POINTL, S_OK, WPARAM,
};
use ::windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use ::windows::Win32::System::Com::{
    IAdviseSink, IDataObject, IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, DATADIR_GET, DVASPECT_CONTENT,
    FORMATETC, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
};
use ::windows::Win32::System::LibraryLoader::GetModuleHandleW;
use ::windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE};
use ::windows::Win32::System::Ole::{
    DoDragDrop, IDropSource, IDropSource_Impl, IDropTarget, IDropTarget_Impl, OleInitialize, RegisterDragDrop,
    ReleaseStgMedium, RevokeDragDrop, CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE,
};
use ::windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use ::windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT,
};
use ::windows::Win32::UI::Shell::{DragQueryFileW, SHCreateStdEnumFmtEtc, HDROP};
use ::windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, KillTimer,
    LoadCursorW, PostMessageW, RegisterClassW, SetForegroundWindow, SetLayeredWindowAttributes, SetTimer, SetWindowPos,
    ShowWindow, TranslateMessage, WindowFromPoint, HWND_MESSAGE, HWND_TOPMOST, IDC_ARROW, LWA_ALPHA, MSG,
    SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SW_SHOWNOACTIVATE, WINDOW_EX_STYLE, WM_APP, WM_LBUTTONDOWN, WM_TIMER,
    WNDCLASSW, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

/// `DragUi::probe` promises an answer within 150 ms, and a sleep ends a little late.
const PROBE_WAIT: Duration = Duration::from_millis(140);
/// How long the probe's window stays once files were found: the engine's Esc must end the drag
/// before it is over anything else.
const PROBE_LINGER: Duration = Duration::from_millis(300);
/// The widths and heights of the windows.
const PROBE_SIZE: i32 = 100;
const SOURCE_SIZE: i32 = 40;
/// Nearly invisible; at 0 the mouse would go through.
const ALPHA: u8 = 1;
/// How often to look whether a new window is under the cursor, and for how long.
const READY_POLL: Duration = Duration::from_millis(10);
const READY_WAIT: Duration = Duration::from_millis(1500);

const CLASS: PCWSTR = w!("LocalKVM-drag");
/// To the control window: there are commands.
const WM_WAKE: u32 = WM_APP;
/// Timers, each of the window it is about.
const TIMER_READY: usize = 1;
const TIMER_PROBE: usize = 2;

pub struct WinUi {
    turns: Arc<Turns>,
    inbox: Arc<Mutex<Inbox>>,
}

/// A window to show.
struct Shown {
    items: Vec<(PathBuf, bool)>,
    events: Sender<UiEvent>,
    turn: u64,
    turns: Arc<Turns>,
}

impl Shown {
    /// Neither cancelled nor replaced.
    fn wanted(&self) -> bool {
        self.turns.may_start(self.turn)
    }
}

enum Cmd {
    Show(Shown),
    /// Remove what is cancelled.
    Hide,
    Probe(Answer),
}

#[derive(Default)]
struct Inbox {
    cmds: VecDeque<Cmd>,
    control: Control,
}

/// The window that is woken for commands.
#[derive(Default)]
enum Control {
    #[default]
    Starting,
    Up(isize),
    /// There is no thread: commands are dropped.
    Failed,
}

impl WinUi {
    pub fn new() -> WinUi {
        // The helper is a process of its own; to be set before it has any window.
        platform::init();
        let inbox = Arc::<Mutex<Inbox>>::default();
        let theirs = inbox.clone();
        let spawned = thread::Builder::new().name("drag-ui".into()).spawn(move || {
            if let Err(e) = run(&theirs) {
                fail(&theirs, &e);
            }
        });
        if let Err(e) = spawned {
            fail(&inbox, &e);
        }
        WinUi { turns: Arc::default(), inbox }
    }

    fn post(&self, cmd: Cmd) {
        let mut inbox = self.inbox.lock().unwrap();
        if matches!(inbox.control, Control::Failed) {
            return;
        }
        inbox.cmds.push_back(cmd);
        if let Control::Up(control) = inbox.control {
            let _ = unsafe { PostMessageW(Some(HWND(control as _)), WM_WAKE, WPARAM(0), LPARAM(0)) };
        }
    }
}

fn fail(inbox: &Mutex<Inbox>, e: &dyn std::fmt::Display) {
    warn!("files cannot be dragged to or from the other computer: {e}");
    *inbox.lock().unwrap() = Inbox { cmds: VecDeque::new(), control: Control::Failed };
}

impl DragUi for WinUi {
    fn arm(&self) {}

    fn probe(&self, reply: Reply) {
        self.post(Cmd::Probe(Answer::within(PROBE_WAIT, reply)));
    }

    fn show(&self, items: Vec<(PathBuf, bool)>, events: Sender<UiEvent>) {
        let turn = self.turns.show();
        self.post(Cmd::Show(Shown { items, events, turn, turns: self.turns.clone() }));
    }

    fn cancel(&self) {
        self.turns.cancel();
        self.post(Cmd::Hide);
    }
}

// ---------------------------------------------------------------- the thread

thread_local! {
    static UI: Ui = Ui::default();
}

/// What the STA thread has. Most calls to Windows can come back here through `window_proc`, so
/// nothing stays borrowed during one.
#[derive(Default)]
struct Ui {
    inbox: OnceCell<Arc<Mutex<Inbox>>>,
    /// The window shown or dragged from.
    up: RefCell<Option<Rc<Up>>>,
    /// `DoDragDrop` runs, for `up`.
    dragging: Cell<bool>,
    /// Shown once that drag is over: only one can run.
    waiting: RefCell<Option<Shown>>,
    probe: Cell<Option<HWND>>,
}

struct Up {
    hwnd: HWND,
    shown: Shown,
    /// When to give up getting it under the cursor.
    until: Instant,
}

fn run(inbox: &Arc<Mutex<Inbox>>) -> Result<()> {
    unsafe {
        OleInitialize(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance()?,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassW(&class); // if it fails, so does the next call
        let control = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            w!("LocalKVM"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance()?),
            None,
        )?;
        inbox.lock().unwrap().control = Control::Up(control.0 as isize);
    }
    UI.with(|ui| {
        let _ = ui.inbox.set(inbox.clone());
        ui.work(); // what came before the window
    });
    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

fn instance() -> Result<HINSTANCE> {
    Ok(unsafe { GetModuleHandleW(None) }?.into())
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_WAKE => UI.with(Ui::work),
        WM_TIMER if w.0 == TIMER_READY => UI.with(|ui| ui.look(hwnd)),
        WM_TIMER if w.0 == TIMER_PROBE => UI.with(|ui| {
            if ui.probe.get() == Some(hwnd) {
                ui.close_probe();
            }
        }),
        WM_LBUTTONDOWN => UI.with(|ui| ui.press(hwnd)),
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    LRESULT(0)
}

impl Ui {
    /// Does what was asked. Also runs inside `DoDragDrop`.
    fn work(&self) {
        while let Some(cmd) = self.next_cmd() {
            match cmd {
                Cmd::Show(shown) => self.show(shown),
                Cmd::Hide => self.hide(),
                Cmd::Probe(answer) => self.probe(answer),
            }
        }
    }

    fn next_cmd(&self) -> Option<Cmd> {
        self.inbox.get()?.lock().unwrap().cmds.pop_front()
    }

    fn up(&self) -> Option<Rc<Up>> {
        self.up.borrow().clone()
    }

    fn show(&self, shown: Shown) {
        if !shown.wanted() {
            return;
        }
        self.close_probe();
        if self.dragging.get() {
            self.waiting.replace(Some(shown));
            return nudge(); // the drag running is replaced, and must notice
        }
        self.close();
        let hwnd = match create(SOURCE_SIZE, cursor().unwrap_or_default()) {
            Ok(hwnd) => hwnd,
            Err(e) => return warn!("no drag window: {e}"), // the engine gives up on it
        };
        self.up.replace(Some(Rc::new(Up { hwnd, shown, until: Instant::now() + READY_WAIT })));
        self.look(hwnd);
    }

    fn hide(&self) {
        // A window shown since the `cancel` stays.
        if self.up().is_none_or(|up| up.shown.wanted()) {
            return;
        }
        if self.dragging.get() {
            nudge();
        } else {
            self.close();
        }
    }

    /// Removes the window. Not while it is dragged from: the drag has the keyboard through it.
    fn close(&self) {
        if let Some(up) = self.up.take() {
            let _ = unsafe { DestroyWindow(up.hwnd) };
        }
    }

    /// Says `Ready` once a press at the cursor would go to the window, else looks again later.
    fn look(&self, hwnd: HWND) {
        let Some(up) = self.up().filter(|up| up.hwnd == hwnd) else { return };
        let _ = unsafe { KillTimer(Some(hwnd), TIMER_READY) };
        if self.dragging.get() || !up.shown.wanted() {
            return;
        }
        // None while another desktop has the input, as at the lock screen.
        if let Some(at) = cursor() {
            // Again each time: the cursor may have moved, or another topmost window come up.
            let (x, y) = (at.x - SOURCE_SIZE / 2, at.y - SOURCE_SIZE / 2);
            let _ = unsafe { SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE) };
            if cursor() == Some(at) && unsafe { WindowFromPoint(at) } == hwnd {
                let _ = up.shown.events.send(UiEvent::Ready);
                return;
            }
        }
        if Instant::now() < up.until {
            set_timer(hwnd, TIMER_READY, READY_POLL);
        } else {
            warn!("no drag: the drag window did not get under the cursor"); // the engine gives up on it
        }
    }

    /// The button went down on the window: drags the files, until they are dropped or not.
    fn press(&self, hwnd: HWND) {
        let Some(up) = self.up().filter(|up| up.hwnd == hwnd) else { return };
        if self.dragging.get() || !up.shown.wanted() {
            return;
        }
        self.dragging.set(true);
        let mut effect = DROPEFFECT_NONE;
        let result = unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_READY);
            // Out of the way of the drop, but not hidden: another window would get the keyboard,
            // and with it the Esc that is to cancel the drag. The press has activated this one.
            let _ = SetWindowPos(hwnd, None, -32000, -32000, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            let _ = SetForegroundWindow(hwnd);
            let _ = up.shown.events.send(UiEvent::Began);
            let data: IDataObject = Files(up.clone()).into();
            let source: IDropSource = Source(up.clone()).into();
            DoDragDrop(&data, &source, DROPEFFECT_COPY, &mut effect)
        };
        self.dragging.set(false);
        if result.is_err() {
            warn!("the files could not be dragged: {}", result.message());
        }
        let dropped = taken(result == DRAGDROP_S_DROP, effect.0);
        let _ = up.shown.events.send(UiEvent::Ended { dropped });
        self.close();
        let waiting = self.waiting.take();
        if let Some(shown) = waiting {
            self.show(shown);
        }
    }

    fn probe(&self, answer: Answer) {
        self.close_probe();
        if !answer.awaited() {
            return; // too late: this thread was busy
        }
        // What is dragged from here came from the other computer.
        if self.dragging.get() || self.up().is_some() {
            answer.give(Seen::Nothing);
            return;
        }
        if let Err(e) = self.open_probe(&answer) {
            warn!("cannot tell what is dragged: {e}");
            answer.give(Seen::Unknown);
        }
    }

    fn open_probe(&self, answer: &Answer) -> Result<()> {
        let mut at = POINT::default();
        unsafe { GetCursorPos(&mut at) }?;
        let hwnd = create(PROBE_SIZE, at)?;
        self.probe.set(Some(hwnd));
        let target: IDropTarget = Target { hwnd, answer: answer.clone(), entered: Cell::new(false) }.into();
        unsafe { RegisterDragDrop(hwnd, &target) }.inspect_err(|_| self.close_probe())?;
        set_timer(hwnd, TIMER_PROBE, PROBE_WAIT);
        answer.watching(true);
        nudge();
        Ok(())
    }

    fn close_probe(&self) {
        if let Some(hwnd) = self.probe.take() {
            unsafe {
                let _ = RevokeDragDrop(hwnd);
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

/// A window above the others and centred on `at`, shown without activating it.
fn create(size: i32, at: POINT) -> Result<HWND> {
    unsafe {
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
            CLASS,
            w!("LocalKVM"),
            WS_POPUP,
            at.x - size / 2,
            at.y - size / 2,
            size,
            size,
            None,
            None,
            Some(instance()?),
            None,
        )?;
        if let Err(e) = SetLayeredWindowAttributes(hwnd, COLORREF(0), ALPHA, LWA_ALPHA) {
            let _ = DestroyWindow(hwnd);
            return Err(e);
        }
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        Ok(hwnd)
    }
}

fn set_timer(hwnd: HWND, id: usize, after: Duration) {
    unsafe { SetTimer(Some(hwnd), id, after.as_millis() as u32, None) };
}

fn cursor() -> Option<POINT> {
    let mut at = POINT::default();
    unsafe { GetCursorPos(&mut at) }.ok().map(|()| at)
}

/// Moves the mouse a little and back: a drag looks at what is under it, and whether to go on,
/// only when there is input.
fn nudge() {
    let Some(at) = cursor() else { return };
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    let _ = unsafe { GetMonitorInfoW(MonitorFromPoint(at, MONITOR_DEFAULTTONEAREST), &mut info) };
    let dx = step(at.x, info.rcMonitor.left, info.rcMonitor.right);
    let inputs = [dx, -dx].map(|dx| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dwFlags: MOUSEEVENTF_MOVE, ..Default::default() } },
    });
    unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
}

// ---------------------------------------------------------------- what is dragged here

// Not agile: these belong to the STA thread, and hold what no other may touch.
#[implement(IDropTarget, Agile = false)]
struct Target {
    hwnd: HWND,
    answer: Answer,
    entered: Cell<bool>,
}

#[allow(non_snake_case)]
impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(
        &self,
        data: Ref<'_, IDataObject>,
        _keys: MODIFIERKEYS_FLAGS,
        _at: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        unsafe { *effect = DROPEFFECT_NONE };
        if self.entered.replace(true) {
            return Ok(()); // the cursor left and came back
        }
        // Reading the files waits for the other application, and the window may go meanwhile.
        let _keep: IDropTarget = self.to_interface();
        self.answer.watching(false); // there is a drag: late, its files are not none
        let files = data.as_ref().map(files_in).unwrap_or_default();
        let found = !files.is_empty();
        let in_time = self.answer.give(Seen::files(files));
        let stay = if found && in_time { PROBE_LINGER } else { Duration::ZERO };
        // Not removed from in here: OLE is still using it.
        set_timer(self.hwnd, TIMER_PROBE, stay);
        Ok(())
    }

    fn DragOver(&self, _keys: MODIFIERKEYS_FLAGS, _at: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        unsafe { *effect = DROPEFFECT_NONE };
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        Ok(())
    }

    fn Drop(
        &self,
        _data: Ref<'_, IDataObject>,
        _keys: MODIFIERKEYS_FLAGS,
        _at: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        unsafe { *effect = DROPEFFECT_NONE };
        Ok(())
    }
}

/// The paths `data` offers; none if it is something else than files.
fn files_in(data: &IDataObject) -> Vec<PathBuf> {
    unsafe {
        let Ok(mut medium) = data.GetData(&files_format()) else { return Vec::new() };
        let mut files = Vec::new();
        if medium.tymed == TYMED_HGLOBAL.0 as u32 {
            let memory = medium.u.hGlobal;
            let at = GlobalLock(memory) as *const u8;
            if !at.is_null() {
                let paths = hdrop_paths(std::slice::from_raw_parts(at, GlobalSize(memory)));
                let _ = GlobalUnlock(memory);
                files = match paths {
                    Some(paths) => paths.iter().map(|path| OsString::from_wide(path).into()).collect(),
                    None => query_files(HDROP(memory.0)),
                };
            }
        }
        ReleaseStgMedium(&mut medium);
        files
    }
}

/// For a list that is not UTF-16.
unsafe fn query_files(drop: HDROP) -> Vec<PathBuf> {
    let path = |i| {
        let mut path = vec![0; DragQueryFileW(drop, i, None) as usize + 1];
        let len = DragQueryFileW(drop, i, Some(&mut path)) as usize;
        OsString::from_wide(&path[..len]).into()
    };
    (0..DragQueryFileW(drop, u32::MAX, None)).map(path).collect()
}

fn files_format() -> FORMATETC {
    FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
}

// ---------------------------------------------------------------- what is dragged from here

#[implement(IDropSource, Agile = false)]
struct Source(Rc<Up>);

#[allow(non_snake_case)]
impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        match next(self.0.shown.wanted(), escape.as_bool(), keys.0 & MK_LBUTTON.0 != 0) {
            Next::GoOn => S_OK,
            Next::Drop => DRAGDROP_S_DROP,
            Next::Cancel => DRAGDROP_S_CANCEL,
        }
    }

    fn GiveFeedback(&self, _effect: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

#[implement(IDataObject, Agile = false)]
struct Files(Rc<Up>);

#[allow(non_snake_case)]
impl IDataObject_Impl for Files_Impl {
    fn GetData(&self, format: *const FORMATETC) -> Result<STGMEDIUM> {
        let shown = &self.0.shown;
        // Cancelled, there is nothing left to drop. A drop under way when the next window is
        // shown still gets its files.
        if self.QueryGetData(format) != S_OK || !shown.turns.may_drop(shown.turn) {
            return Err(DV_E_FORMATETC.into());
        }
        let block = hdrop(shown.items.iter().map(|(path, _)| path.as_os_str().encode_wide().collect()));
        unsafe {
            let memory = GlobalAlloc(GMEM_MOVEABLE, block.len())?;
            let mut medium = STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 { hGlobal: memory },
                pUnkForRelease: ManuallyDrop::new(None),
            };
            let to = GlobalLock(memory) as *mut u8;
            if to.is_null() {
                ReleaseStgMedium(&mut medium);
                return Err(E_OUTOFMEMORY.into());
            }
            std::ptr::copy_nonoverlapping(block.as_ptr(), to, block.len());
            let _ = GlobalUnlock(memory);
            Ok(medium)
        }
    }

    fn GetDataHere(&self, _format: *const FORMATETC, _medium: *mut STGMEDIUM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, format: *const FORMATETC) -> HRESULT {
        let (asked, ours) = (unsafe { &*format }, files_format());
        if asked.cfFormat == ours.cfFormat && asked.tymed & ours.tymed != 0 && asked.dwAspect == ours.dwAspect {
            S_OK
        } else {
            DV_E_FORMATETC
        }
    }

    fn GetCanonicalFormatEtc(&self, _asked: *const FORMATETC, _same: *mut FORMATETC) -> HRESULT {
        E_NOTIMPL
    }

    fn SetData(&self, _format: *const FORMATETC, _medium: *const STGMEDIUM, _release: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EnumFormatEtc(&self, direction: u32) -> Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        unsafe { SHCreateStdEnumFmtEtc(&[files_format()]) }
    }

    fn DAdvise(&self, _format: *const FORMATETC, _flags: u32, _sink: Ref<'_, IAdviseSink>) -> Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _connection: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// Windows itself reads the paths back.
    #[test]
    fn the_files_offered_are_the_files_found() {
        let items = vec![(PathBuf::from("C:\\가 나\\a.txt"), false), (PathBuf::from("C:\\d"), true)];
        let turns = Arc::new(Turns::default());
        let shown = Shown { items, events: mpsc::channel().0, turn: turns.show(), turns: turns.clone() };
        let up = Up { hwnd: HWND::default(), shown, until: Instant::now() };
        let data: IDataObject = Files(Rc::new(up)).into();
        assert_eq!(files_in(&data), [PathBuf::from("C:\\가 나\\a.txt"), "C:\\d".into()]);
        let text = FORMATETC { cfFormat: 1, ..files_format() };
        assert!(unsafe { data.GetData(&text) }.is_err());
        turns.cancel();
        assert!(files_in(&data).is_empty(), "cancelled");
    }
}

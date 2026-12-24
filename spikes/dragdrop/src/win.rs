use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};
use windows::core::{implement, w, Ref, BOOL, HRESULT, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT};
use windows::Win32::System::Ole::*;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::{DragQueryFileW, IsUserAnAdmin, SHCreateStdEnumFmtEtc, DROPFILES, HDROP};
use windows::Win32::UI::WindowsAndMessaging::*;

/// Marks what this tool injects, so its own hook lets it through.
const MARK: usize = 0x4452_4147;
const CF_HDROP_ID: u16 = 15;

static DELAY: AtomicU64 = AtomicU64::new(0);
static RELEASING: AtomicBool = AtomicBool::new(false);
static STARTED: AtomicBool = AtomicBool::new(false);
static PATHS: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();

fn send(inputs: &[INPUT]) {
    unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
}

fn mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32) {
    send(&[INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dy, mouseData: 0, dwFlags: flags, time: 0, dwExtraInfo: MARK } },
    }]);
}

fn escape() {
    for flags in [KEYBD_EVENT_FLAGS(0), KEYEVENTF_KEYUP] {
        send(&[INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VK_ESCAPE, wScan: 0, dwFlags: flags, time: 0, dwExtraInfo: MARK } },
        }]);
    }
}

/// Lifts the injected button.
pub fn lift() {
    mouse(MOUSEEVENTF_LEFTUP, 0, 0);
}

/// Explorer cannot drag to or from an elevated window: the answer would be a false "no".
fn elevated() -> bool {
    let yes = unsafe { IsUserAnAdmin() }.as_bool();
    if yes {
        eprintln!("관리자 권한으로 실행하면 결과가 틀립니다. 일반 터미널에서 다시 실행하세요.");
    }
    yes
}

fn left_down() -> bool {
    unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0 }
}

fn cursor() -> POINT {
    let mut p = POINT::default();
    let _ = unsafe { GetCursorPos(&mut p) };
    p
}

fn pump() {
    let mut msg = MSG::default();
    while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
        let _ = unsafe { TranslateMessage(&msg) };
        unsafe { DispatchMessageW(&msg) };
    }
}

fn hdrop_format() -> FORMATETC {
    FORMATETC {
        cfFormat: CF_HDROP_ID,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
}

unsafe fn window(class: PCWSTR, proc: WNDPROC, at: POINT, size: i32, alpha: u8) -> HWND {
    let instance: HINSTANCE = GetModuleHandleW(None).expect("module").into();
    let wc = WNDCLASSW { lpfnWndProc: proc, hInstance: instance, lpszClassName: class, ..Default::default() };
    RegisterClassW(&wc);
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
        class,
        w!("dragspike"),
        WS_POPUP,
        at.x - size / 2,
        at.y - size / 2,
        size,
        size,
        None,
        None,
        Some(instance),
        None,
    )
    .expect("window");
    SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA).expect("layered");
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    hwnd
}

unsafe extern "system" fn plain_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    DefWindowProcW(hwnd, msg, w, l)
}

// ------------------------------------------------------------------ read

static GOT: AtomicBool = AtomicBool::new(false);

#[implement(IDropTarget)]
struct Target {
    shown: std::cell::Cell<Instant>,
}

fn dropped_files(data: &IDataObject) -> Vec<String> {
    unsafe {
        let Ok(mut medium) = data.GetData(&hdrop_format()) else { return Vec::new() };
        let drop = HDROP(medium.u.hGlobal.0);
        let count = DragQueryFileW(drop, u32::MAX, None);
        let files = (0..count)
            .map(|i| {
                let mut buf = vec![0u16; DragQueryFileW(drop, i, None) as usize + 1];
                let n = DragQueryFileW(drop, i, Some(&mut buf)) as usize;
                String::from_utf16_lossy(&buf[..n])
            })
            .collect();
        ReleaseStgMedium(&mut medium);
        files
    }
}

#[allow(non_snake_case)]
impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(&self, data: Ref<'_, IDataObject>, _k: MODIFIERKEYS_FLAGS, _pt: &POINTL, effect: *mut DROPEFFECT) -> windows::core::Result<()> {
        let files = data.as_ref().map(dropped_files).unwrap_or_default();
        let ms = self.shown.get().elapsed().as_millis();
        if files.is_empty() {
            println!("DRAG (파일 아님, {ms}ms)");
        } else {
            println!("FILES: {} ({ms}ms)", files.join(", "));
        }
        GOT.store(true, Ordering::SeqCst);
        unsafe { *effect = DROPEFFECT_NONE };
        Ok(())
    }

    fn DragOver(&self, _k: MODIFIERKEYS_FLAGS, _pt: &POINTL, effect: *mut DROPEFFECT) -> windows::core::Result<()> {
        unsafe { *effect = DROPEFFECT_NONE };
        Ok(())
    }

    fn DragLeave(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn Drop(&self, _data: Ref<'_, IDataObject>, _k: MODIFIERKEYS_FLAGS, _pt: &POINTL, effect: *mut DROPEFFECT) -> windows::core::Result<()> {
        unsafe { *effect = DROPEFFECT_NONE };
        Ok(())
    }
}

pub fn read() {
    if elevated() {
        return;
    }
    unsafe {
        let _ = SetProcessDPIAware();
        OleInitialize(None).expect("OLE");
    }
    println!("파일을 끌어 화면 오른쪽 끝에 대 보세요. 끝내려면 Ctrl+C.");
    let mut armed = true;
    loop {
        pump();
        let at = cursor();
        let edge = at.x >= unsafe { GetSystemMetrics(SM_CXSCREEN) } - 1;
        if !left_down() {
            armed = true;
        } else if armed && edge {
            armed = false;
            GOT.store(false, Ordering::SeqCst);
            unsafe {
                let shown = Instant::now();
                let hwnd = window(w!("dragspike-target"), Some(plain_proc), at, 100, 1);
                let target: IDropTarget = Target { shown: std::cell::Cell::new(shown) }.into();
                RegisterDragDrop(hwnd, &target).expect("register");
                // The source looks for a new target when the mouse moves.
                mouse(MOUSEEVENTF_MOVE, -2, 0);
                mouse(MOUSEEVENTF_MOVE, 2, 0);
                while !GOT.load(Ordering::SeqCst) && shown.elapsed() < Duration::from_millis(1500) {
                    pump();
                    thread::sleep(Duration::from_millis(2));
                }
                if GOT.load(Ordering::SeqCst) {
                    escape();
                    let until = Instant::now() + Duration::from_millis(200);
                    while Instant::now() < until {
                        pump();
                        thread::sleep(Duration::from_millis(2));
                    }
                } else {
                    println!("NO FILES (1500ms)");
                }
                let _ = RevokeDragDrop(hwnd);
                let _ = DestroyWindow(hwnd);
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
}

// ------------------------------------------------------------------ drag

/// A CF_HDROP block naming paths that need not exist.
fn hdrop(paths: &[&Path]) -> windows::core::Result<HGLOBAL> {
    let mut names: Vec<u16> = Vec::new();
    for p in paths {
        names.extend(p.to_string_lossy().encode_utf16());
        names.push(0);
    }
    names.push(0);
    let header = std::mem::size_of::<DROPFILES>();
    unsafe {
        let block = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, header + names.len() * 2)?;
        let base = GlobalLock(block) as *mut u8;
        (base as *mut DROPFILES).write_unaligned(DROPFILES { pFiles: header as u32, fWide: true.into(), ..Default::default() });
        std::ptr::copy_nonoverlapping(names.as_ptr() as *const u8, base.add(header), names.len() * 2);
        let _ = GlobalUnlock(block);
        Ok(block)
    }
}

#[implement(IDataObject)]
struct Data;

#[allow(non_snake_case)]
impl IDataObject_Impl for Data_Impl {
    fn GetData(&self, format: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
        if self.QueryGetData(format) != S_OK {
            return Err(DV_E_FORMATETC.into());
        }
        let (file, folder) = PATHS.get().expect("paths");
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: hdrop(&[file, folder])? },
            pUnkForRelease: ManuallyDrop::new(None),
        })
    }

    fn GetDataHere(&self, _f: *const FORMATETC, _m: *mut STGMEDIUM) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, format: *const FORMATETC) -> HRESULT {
        let f = unsafe { &*format };
        if f.cfFormat == CF_HDROP_ID && f.tymed & TYMED_HGLOBAL.0 as u32 != 0 && f.dwAspect == DVASPECT_CONTENT.0 {
            S_OK
        } else {
            DV_E_FORMATETC
        }
    }

    fn GetCanonicalFormatEtc(&self, _in: *const FORMATETC, _out: *mut FORMATETC) -> HRESULT {
        E_NOTIMPL
    }

    fn SetData(&self, _f: *const FORMATETC, _m: *const STGMEDIUM, _release: BOOL) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EnumFormatEtc(&self, direction: u32) -> windows::core::Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        unsafe { SHCreateStdEnumFmtEtc(&[hdrop_format()]) }
    }

    fn DAdvise(&self, _f: *const FORMATETC, _flags: u32, _sink: Ref<'_, IAdviseSink>) -> windows::core::Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _id: u32) -> windows::core::Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

#[implement(IDropSource)]
struct Source;

#[allow(non_snake_case)]
impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() {
            DRAGDROP_S_CANCEL
        } else if keys.0 & MK_LBUTTON.0 == 0 {
            DRAGDROP_S_DROP
        } else {
            S_OK
        }
    }

    fn GiveFeedback(&self, _effect: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// The click that stands for the other computer's button release.
fn request_release() {
    if RELEASING.swap(true, Ordering::SeqCst) {
        return;
    }
    let started = Instant::now();
    println!("RELEASE REQUESTED");
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(DELAY.load(Ordering::SeqCst)));
        let (file, folder) = PATHS.get().expect("paths");
        match crate::create_files(file, folder) {
            Ok(()) => println!("FILES CREATED ({}ms)", started.elapsed().as_millis()),
            Err(e) => println!("cannot create the files: {e}"),
        }
        mouse(MOUSEEVENTF_LEFTUP, 0, 0);
        println!("UP");
    });
}

unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let ms = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        if ms.dwExtraInfo != MARK {
            match wparam.0 as u32 {
                WM_LBUTTONDOWN => {
                    request_release();
                    return LRESULT(1);
                }
                WM_LBUTTONUP => return LRESULT(1),
                // Swallowing moves after the release request keeps the cursor where it was let go.
                WM_MOUSEMOVE if RELEASING.load(Ordering::SeqCst) => return LRESULT(1),
                _ => {}
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

unsafe extern "system" fn source_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_LBUTTONDOWN && !STARTED.swap(true, Ordering::SeqCst) {
        println!("DOWN");
        let data: IDataObject = Data.into();
        let source: IDropSource = Source.into();
        let mut effect = DROPEFFECT_NONE;
        // Off the screen rather than hidden: hiding would hand activation to another app.
        let _ = SetWindowPos(hwnd, None, -32000, -32000, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        println!("DRAG STARTED");
        let result = DoDragDrop(&data, &source, DROPEFFECT_COPY, &mut effect);
        println!("ENDED result={:#010x} effect={} (0=거절/취소, 1=복사)", result.0, effect.0);
        PostQuitMessage(0);
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, w, l)
}

pub fn drag(delay: u64) {
    if elevated() {
        return;
    }
    DELAY.store(delay, Ordering::SeqCst);
    unsafe {
        let _ = SetProcessDPIAware();
        OleInitialize(None).expect("OLE");
    }
    let paths = crate::planned_paths();
    println!("끌 항목(아직 없음): {} , {}", paths.0.display(), paths.1.display());
    PATHS.set(paths).expect("once");
    println!("3초 안에 커서를 빈 곳에 두세요. 그다음에는 마우스를 움직여 대상 위에서 한 번 클릭하면 놓습니다. Esc는 취소.");
    thread::sleep(Duration::from_secs(3));

    // Whatever happens, the button does not stay down.
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(180));
        println!("180초 경과: 이번 실행은 무효입니다. 버튼을 놓고 끝냅니다.");
        lift();
        thread::sleep(Duration::from_millis(500));
        std::process::exit(1);
    });
    unsafe {
        let _window = window(w!("dragspike-source"), Some(source_proc), cursor(), 40, 90);
        // The hook has its own thread, so a busy drag cannot stall it.
        let (ready, wait) = std::sync::mpsc::channel();
        let hooking = thread::spawn(move || {
            let installed = SetWindowsHookExW(WH_MOUSE_LL, Some(hook), None, 0).expect("hook");
            let mut msg = MSG::default();
            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            ready.send(GetCurrentThreadId()).expect("ready");
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {}
            let _ = UnhookWindowsHookEx(installed);
        });
        let hook_thread = wait.recv().expect("hook thread");
        pump();
        mouse(MOUSEEVENTF_LEFTDOWN, 0, 0);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        // Esc during the delay ends here before the release thread fires: always lift.
        lift();
        // Gone before the sleep below, or every mouse event would wait for it.
        let _ = PostThreadMessageW(hook_thread, WM_QUIT, WPARAM(0), LPARAM(0));
        let _ = hooking.join();
    }
    // Leave the files and the target a moment.
    thread::sleep(Duration::from_secs(2));
}

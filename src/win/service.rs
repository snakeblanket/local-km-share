//! The `--service` mode. It runs as SYSTEM, opens no network, and does one thing: when the GUI
//! of the console session asks, it starts the engine there as SYSTEM, and ends it again when
//! the GUI goes or the session does. Nothing from the client but the request itself is used.
//!
//! One thread owns the engine and every control connection, and never waits on a client (the
//! pipes are polled), so a silent or stuck one holds up nothing.

use std::ffi::{c_void, OsString};
use std::io::Write;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use windows_service::service::{
    ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
    SessionChangeReason,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult, ServiceStatusHandle};
use windows_service::{define_windows_service, service_dispatcher};

use ::windows::core::{s, w, PCWSTR, PWSTR};
use ::windows::Win32::Foundation::{GetLastError, LocalFree, ERROR_ALREADY_EXISTS, HANDLE, HLOCAL, WAIT_OBJECT_0};
use ::windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use ::windows::Win32::Security::{
    DuplicateTokenEx, GetTokenInformation, SecurityImpersonation, TokenPrimary, TokenSessionId, PSECURITY_DESCRIPTOR,
    SECURITY_ATTRIBUTES, TOKEN_ALL_ACCESS, TOKEN_DUPLICATE, TOKEN_QUERY,
};
use ::windows::Win32::System::Com::CoTaskMemFree;
use ::windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
    TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use ::windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
use ::windows::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTSEnumerateProcessesW, WTSFreeMemory, WTSGetActiveConsoleSessionId,
    WTS_CURRENT_SERVER_HANDLE, WTS_PROCESS_INFOW,
};
use ::windows::Win32::System::Threading::{
    CreateEventW, CreateProcessAsUserW, GetCurrentProcessId, GetExitCodeProcess, OpenEventW, OpenProcess,
    OpenProcessToken, ResumeThread, SetEvent, TerminateProcess, WaitForSingleObject, CREATE_NO_WINDOW,
    CREATE_SUSPENDED, EVENT_MODIFY_STATE, INFINITE, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
    STARTUPINFOW, SYNCHRONIZATION_SYNCHRONIZE,
};
use ::windows::Win32::UI::Shell::{FOLDERID_RoamingAppData, SHGetKnownFolderPath, KF_FLAG_DEFAULT};

use super::pipe::{self, wide, Duplex, Listener};
use super::user;
use crate::svcpolicy::{self, Decision, CONTROL_PIPE, SERVICE_NAME};

/// How often the pipes, the engine and the console session are looked at.
const TICK: Duration = Duration::from_millis(100);
/// How long a control client has to send its request.
const REQUEST_WAIT: Duration = Duration::from_secs(5);
/// Connections waiting with their request; the oldest makes room for another.
const MAX_REQUESTS: usize = 8;
/// What an engine told to stop gets to release the held keys and exit by itself.
const EXIT_GRACE: Duration = Duration::from_secs(2);
const KILL_WAIT_MS: u32 = 5000;
/// Everyone logged on interactively: nobody may be logged on yet when the service starts.
const CONTROL_USERS: &str = "IU";
const LOCAL_SYSTEM: &str = "S-1-5-18";
/// Only SYSTEM may set or wait for an engine's events.
const EVENT_SDDL: &str = "D:P(A;;GA;;;SY)";
/// How long the service manager is told stopping may take: the grace and the kill.
const STOP_HINT: Duration = Duration::from_secs(10);

define_windows_service!(ffi_service_main, service_main);

/// The session this process is in.
pub fn own_session() -> Result<u32> {
    let mut session = 0;
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) }?;
    Ok(session)
}

/// The session at the screen and keyboard (`svcpolicy::NO_SESSION` while none is).
pub fn console_session() -> u32 {
    unsafe { WTSGetActiveConsoleSessionId() }
}

/// Hands this process to the service control manager; fails when it did not start it.
pub fn run() -> Result<()> {
    service_dispatcher::start(SERVICE_NAME, ffi_service_main).context("starting the service dispatcher")
}

enum Input {
    Client(Duplex),
    Stop,
    /// This session logged off or lost the console.
    Gone(u32),
}

fn service_main(_: Vec<OsString>) {
    if let Err(e) = serve() {
        log::error!("the service stopped: {e:#}");
    }
}

fn serve() -> Result<()> {
    let (tx, rx) = mpsc::channel();
    let events = tx.clone();
    let registered: Arc<OnceLock<ServiceStatusHandle>> = Arc::new(OnceLock::new());
    let stopping = registered.clone();
    let status = service_control_handler::register(SERVICE_NAME, move |control| match control {
        ServiceControl::Stop => {
            // Here, before returning: the handler is freed after Stop, so no control may
            // follow it.
            if let Some(status) = stopping.get() {
                if let Err(e) = set_status(status, ServiceState::StopPending, 0) {
                    log::warn!("cannot report that the service is stopping: {e:#}");
                }
            }
            let _ = events.send(Input::Stop);
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::SessionChange(change) => {
            use SessionChangeReason::{ConsoleDisconnect, SessionLogoff};
            if matches!(change.reason, SessionLogoff | ConsoleDisconnect) {
                let _ = events.send(Input::Gone(change.notification.session_id));
            }
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    })?;
    let _ = registered.set(status);
    let result = listen(tx).and_then(|()| {
        set_status(&status, ServiceState::Running, 0)?;
        control_loop(&rx);
        Ok(())
    });
    set_status(&status, ServiceState::Stopped, u32::from(result.is_err()))?;
    result
}

fn set_status(status: &ServiceStatusHandle, state: ServiceState, exit: u32) -> Result<()> {
    let accepted = if state == ServiceState::Running {
        ServiceControlAccept::STOP | ServiceControlAccept::SESSION_CHANGE
    } else {
        ServiceControlAccept::empty()
    };
    status.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: accepted,
        exit_code: ServiceExitCode::Win32(exit),
        checkpoint: u32::from(state == ServiceState::StopPending),
        wait_hint: if state == ServiceState::StopPending { STOP_HINT } else { Duration::default() },
        process_id: None,
    })?;
    Ok(())
}

/// Takes the control pipe and hands its clients to the control loop.
fn listen(tx: Sender<Input>) -> Result<()> {
    let listener = Listener::bind(CONTROL_PIPE, CONTROL_USERS).context("binding the control pipe")?;
    thread::Builder::new().name("control-accept".into()).spawn(move || loop {
        match listener.accept() {
            Ok(conn) => {
                if tx.send(Input::Client(conn)).is_err() {
                    return;
                }
            }
            Err(e) => {
                log::warn!("control pipe: {e}");
                thread::sleep(Duration::from_secs(1));
            }
        }
    })?;
    Ok(())
}

/// A control connection whose request is not complete yet.
struct Request {
    conn: Duplex,
    line: Vec<u8>,
    deadline: Instant,
}

impl Request {
    /// True once the whole line is in; an error once the client is gone or talks nonsense.
    fn complete(&mut self) -> Result<bool> {
        let mut buf = [0; 64];
        let n = pipe::read_ready(&mut self.conn.r, &mut buf)?;
        self.line.extend_from_slice(&buf[..n]);
        if self.line.contains(&b'\n') {
            return Ok(true);
        }
        if self.line.len() > buf.len() || Instant::now() >= self.deadline {
            bail!("no request");
        }
        Ok(false)
    }
}

/// Serves until the service is stopped; the engine does not outlive it.
fn control_loop(rx: &Receiver<Input>) {
    let mut engine: Option<Engine> = None;
    let mut requests: Vec<Request> = Vec::new();
    loop {
        let mut gone = None;
        match rx.recv_timeout(TICK) {
            Ok(Input::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(Input::Client(conn)) => {
                if requests.len() >= MAX_REQUESTS {
                    requests.remove(0);
                }
                requests.push(Request { conn, line: Vec::new(), deadline: Instant::now() + REQUEST_WAIT });
            }
            Ok(Input::Gone(session)) => gone = Some(session),
            Err(RecvTimeoutError::Timeout) => {}
        }
        // Before the requests: what a new one finds must be the engine as it is now.
        engine = engine.and_then(|e| e.check(gone));
        for mut request in std::mem::take(&mut requests) {
            // An engine on its way out still has the port and the pipes.
            if engine.as_ref().is_some_and(|e| e.closing.is_some()) {
                requests.push(request);
                continue;
            }
            match request.complete() {
                Ok(true) => answer(&mut engine, request),
                Ok(false) => requests.push(request),
                Err(_) => {}
            }
        }
    }
    if let Some(e) = engine {
        e.end();
    }
}

fn answer(engine: &mut Option<Engine>, request: Request) {
    let Request { mut conn, line, .. } = request;
    let started =
        if svcpolicy::is_start_request(&line) { start_for(engine, &conn) } else { Err(anyhow!("unknown request")) };
    match started {
        Ok(mut new) => match conn.w.write_all(svcpolicy::reply_line(Ok(())).as_bytes()) {
            Ok(()) => {
                new.control = Some(conn);
                *engine = Some(new);
            }
            Err(_) => new.end(),
        },
        Err(e) => {
            log::warn!("no engine: {e:#}");
            let _ = conn.w.write_all(svcpolicy::reply_line(Err(&format!("{e:#}"))).as_bytes());
        }
    }
}

/// Starts an engine for the session the client of `conn` is in, if the policy allows it.
fn start_for(engine: &mut Option<Engine>, conn: &Duplex) -> Result<Engine> {
    let mut session = 0;
    unsafe { ProcessIdToSessionId(pipe::client_pid(&conn.r)?, &mut session) }?;
    let console = unsafe { WTSGetActiveConsoleSessionId() };
    match svcpolicy::decide(engine.as_ref().map(|e| e.session), session, console) {
        Decision::Start => {}
        Decision::Replace => engine.take().into_iter().for_each(Engine::end),
        Decision::Refuse if session != console => bail!(svcpolicy::NOT_CONSOLE),
        Decision::Refuse => bail!(svcpolicy::ALREADY_RUNNING),
    }
    Engine::start(session)
}

struct Engine {
    session: u32,
    process: OwnedHandle,
    /// Kills the engine when closed, so it cannot outlive the service.
    job: OwnedHandle,
    /// Set, it tells the engine to release what it holds and exit.
    stop: OwnedHandle,
    /// The engine sets it to ask for the Ctrl+Alt+Del screen.
    sas: OwnedHandle,
    /// The engine lives while this is open.
    control: Option<Duplex>,
    /// Set once the engine was told to stop: when to stop waiting for it.
    closing: Option<Instant>,
}

impl Engine {
    fn start(session: u32) -> Result<Engine> {
        let exe = std::env::current_exe().context("locating own executable")?;
        let exe = exe.to_str().context("the executable's path is not Unicode")?;
        let config = config_path(session).context("finding the user's settings folder")?;
        let config = config.to_str().context("the settings path is not Unicode")?;
        let token = system_token(session).context("getting a system token for the session")?;

        let job = unsafe { own(CreateJobObjectW(None, PCWSTR::null())?) };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        unsafe {
            SetInformationJobObject(
                raw(&job),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast::<c_void>(),
                size_of_val(&limits) as u32,
            )
        }?;

        let application = wide(exe);
        let mut cmdline = wide(&svcpolicy::engine_cmdline(exe, session, config));
        let mut desktop = wide(r"winsta0\default");
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            ..Default::default()
        };
        let mut info = PROCESS_INFORMATION::default();
        unsafe {
            CreateProcessAsUserW(
                Some(raw(&token)),
                PCWSTR(application.as_ptr()),
                Some(PWSTR(cmdline.as_mut_ptr())),
                None,
                None,
                false,
                // Suspended: it must be in the job before it can do anything.
                CREATE_NO_WINDOW | CREATE_SUSPENDED,
                None,
                PCWSTR::null(),
                &startup,
                &mut info,
            )
        }
        .context("starting the engine")?;
        let (process, main_thread) = unsafe { (own(info.hProcess), own(info.hThread)) };
        let started =
            unsafe { AssignProcessToJobObject(raw(&job), raw(&process)) }.map_err(anyhow::Error::from).and_then(|()| {
                // Named for the pid, and there before the engine runs and looks for it.
                let stop = create_event(&svcpolicy::stop_event(info.dwProcessId), true)?;
                let sas = create_event(&svcpolicy::sas_event(info.dwProcessId), false)?;
                match unsafe { ResumeThread(raw(&main_thread)) } {
                    u32::MAX => Err(std::io::Error::last_os_error().into()),
                    _ => Ok((stop, sas)),
                }
            });
        match started {
            Ok((stop, sas)) => {
                log::info!("engine started for session {session}");
                Ok(Engine { session, process, job, stop, sas, control: None, closing: None })
            }
            Err(e) => {
                let _ = unsafe { TerminateProcess(raw(&process), 1) };
                Err(e.context("starting the engine"))
            }
        }
    }

    /// The engine as long as it runs, told to stop once it is not to go on running.
    fn check(mut self, gone: Option<u32>) -> Option<Engine> {
        if self.exited(0) {
            // Closing the control connection with it tells the GUI.
            self.log_exit();
            return None;
        }
        if let Some(deadline) = self.closing {
            if Instant::now() >= deadline {
                self.end();
                return None;
            }
            return Some(self);
        }
        let console = unsafe { WTSGetActiveConsoleSessionId() };
        // Nothing more is expected from the client; reading keeps its going visible.
        let mut ignored = [0; 64];
        let client_gone = self.control.as_mut().is_some_and(|c| pipe::read_ready(&mut c.r, &mut ignored).is_err());
        if client_gone || svcpolicy::must_end(self.session, console, gone) {
            self.close();
        }
        // Auto-reset: seeing it set takes the request.
        if self.closing.is_none() && unsafe { WaitForSingleObject(raw(&self.sas), 0) } == WAIT_OBJECT_0 {
            match send_sas() {
                Ok(()) => log::info!("asked Windows for the Ctrl+Alt+Del screen"),
                Err(e) => log::warn!("no Ctrl+Alt+Del screen: {e:#}"),
            }
        }
        Some(self)
    }

    /// Tells it to stop; it has `EXIT_GRACE` to do so.
    fn close(&mut self) {
        if let Err(e) = unsafe { SetEvent(raw(&self.stop)) } {
            log::warn!("cannot tell the engine to stop: {e}");
        }
        self.closing = Some(Instant::now() + EXIT_GRACE);
    }

    /// Stops it, kills it if the grace runs out, and waits until it is gone, so that its port
    /// and pipes are free again.
    fn end(mut self) {
        if self.closing.is_none() {
            self.close();
        }
        let left = self.closing.map_or(EXIT_GRACE, |at| at.saturating_duration_since(Instant::now()));
        if !self.exited(left.as_millis() as u32) {
            log::warn!("the engine did not stop in time: killing it");
            let _ = unsafe { TerminateJobObject(raw(&self.job), 1) };
            self.exited(KILL_WAIT_MS);
        }
        self.log_exit();
    }

    /// Whether it has exited, waiting up to `wait_ms` for that.
    fn exited(&self, wait_ms: u32) -> bool {
        unsafe { WaitForSingleObject(raw(&self.process), wait_ms) == WAIT_OBJECT_0 }
    }

    fn log_exit(&self) {
        let mut code = 0;
        match unsafe { GetExitCodeProcess(raw(&self.process), &mut code) } {
            Ok(()) => log::info!("engine for session {} exited with code {code:#x}", self.session),
            Err(e) => log::warn!("engine for session {}: no exit code: {e}", self.session),
        }
    }
}

/// An event of an engine's, which only SYSTEM can reach. Fails when the name is taken
/// already: whoever made that one could hold its handle.
fn create_event(name: &str, manual_reset: bool) -> Result<OwnedHandle> {
    let name = wide(name);
    let sddl = wide(EVENT_SDDL);
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(sddl.as_ptr()), SDDL_REVISION_1, &mut sd, None)?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        let created = CreateEventW(Some(&attributes), manual_reset, false, PCWSTR(name.as_ptr()));
        // Before anything else can change it.
        let taken = GetLastError() == ERROR_ALREADY_EXISTS;
        LocalFree(Some(HLOCAL(sd.0)));
        let event = own(created.context("creating an engine event")?);
        if taken {
            bail!("an engine event's name is taken");
        }
        Ok(event)
    }
}

/// For the engine: runs `stop` on a thread of its own once the service says to.
pub fn on_stop_signal(stop: impl FnOnce() + Send + 'static) -> Result<()> {
    let name = wide(&svcpolicy::stop_event(unsafe { GetCurrentProcessId() }));
    let event = unsafe { own(OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(name.as_ptr()))?) };
    thread::Builder::new().name("service-stop".into()).spawn(move || {
        if unsafe { WaitForSingleObject(raw(&event), INFINITE) } == WAIT_OBJECT_0 {
            stop();
        }
    })?;
    Ok(())
}

/// Raises the Ctrl+Alt+Del screen of the console session, which Windows allows a service
/// when the `SoftwareSASGeneration` policy says so (the installer sets it). `SendSAS` says
/// nothing about whether it worked. Loaded at run time: MinGW has no import library for it.
fn send_sas() -> Result<()> {
    let library = unsafe { LoadLibraryExW(w!("sas.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }?;
    let send = unsafe { GetProcAddress(library, s!("SendSAS")) }.context("sas.dll has no SendSAS")?;
    // `VOID WINAPI SendSAS(BOOL AsUser)`; we are not the user.
    let send: unsafe extern "system" fn(i32) = unsafe { std::mem::transmute(send) };
    unsafe { send(0) };
    Ok(())
}

/// For the engine: asks the service that started it for the Ctrl+Alt+Del screen. Fails when
/// no service did.
pub fn request_secure_attention() -> Result<()> {
    let name = wide(&svcpolicy::sas_event(unsafe { GetCurrentProcessId() }));
    let event = unsafe { own(OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(name.as_ptr()))?) };
    unsafe { SetEvent(raw(&event)) }?;
    Ok(())
}

/// `%APPDATA%\local-kvm\config.toml` of the user logged on to `session`.
fn config_path(session: u32) -> Result<PathBuf> {
    let token = user::session_token(session)?;
    let folder = unsafe {
        let folder = SHGetKnownFolderPath(&FOLDERID_RoamingAppData, KF_FLAG_DEFAULT, Some(raw(&token)))?;
        let path = OsString::from_wide(folder.as_wide());
        CoTaskMemFree(Some(folder.0.cast()));
        PathBuf::from(path)
    };
    Ok(folder.join("local-kvm").join("config.toml"))
}

/// A copy of the token of `winlogon.exe` in `session`: SYSTEM, in that session.
fn system_token(session: u32) -> Result<OwnedHandle> {
    for pid in winlogon_pids(session)? {
        // By the time it is opened the pid may be another process's: the token itself decides.
        let token = unsafe {
            let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { continue };
            let process = own(process);
            let mut token = HANDLE::default();
            if OpenProcessToken(raw(&process), TOKEN_DUPLICATE | TOKEN_QUERY, &mut token).is_err() {
                continue;
            }
            own(token)
        };
        if user::token_sid(&token)? != LOCAL_SYSTEM || token_session(&token)? != session {
            continue;
        }
        let mut copy = HANDLE::default();
        unsafe {
            DuplicateTokenEx(raw(&token), TOKEN_ALL_ACCESS, None, SecurityImpersonation, TokenPrimary, &mut copy)?;
            return Ok(own(copy));
        }
    }
    bail!("no winlogon.exe running as SYSTEM in session {session}")
}

fn winlogon_pids(session: u32) -> Result<Vec<u32>> {
    let mut list: *mut WTS_PROCESS_INFOW = std::ptr::null_mut();
    let mut count = 0;
    unsafe {
        WTSEnumerateProcessesW(Some(WTS_CURRENT_SERVER_HANDLE), 0, 1, &mut list, &mut count)?;
        let pids = std::slice::from_raw_parts(list, count as usize)
            .iter()
            .filter(|p| p.SessionId == session && !p.pProcessName.is_null())
            .filter(|p| p.pProcessName.to_string().is_ok_and(|n| n.eq_ignore_ascii_case("winlogon.exe")))
            .map(|p| p.ProcessId)
            .collect();
        WTSFreeMemory(list.cast());
        Ok(pids)
    }
}

fn token_session(token: &OwnedHandle) -> Result<u32> {
    let mut session = 0u32;
    let mut len = 0;
    unsafe {
        GetTokenInformation(
            raw(token),
            TokenSessionId,
            Some((&raw mut session).cast()),
            size_of::<u32>() as u32,
            &mut len,
        )
    }?;
    Ok(session)
}

/// Takes ownership of a handle just opened.
unsafe fn own(h: HANDLE) -> OwnedHandle {
    OwnedHandle::from_raw_handle(h.0)
}

fn raw(h: &OwnedHandle) -> HANDLE {
    HANDLE(h.as_raw_handle())
}

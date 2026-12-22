//! Named pipes between the SYSTEM service or engine and the user's processes. Both ends accept
//! only a peer that runs the same executable as their own, and a client also requires the pipe
//! to belong to SYSTEM or the administrators, so that a user cannot take the name first.
//!
//! One connection is two one-way pipes, `<name>.up` (client to server) and `<name>.down`: a
//! synchronous pipe handle serializes its reads and writes, so one duplex handle shared by a
//! reader and a writer thread would deadlock.

use log::warn;
use std::ffi::c_void;
use std::fs::File;
use std::io::{self, Read};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use ::windows::core::{HRESULT, PCWSTR, PWSTR};
use ::windows::Win32::Foundation::{
    LocalFree, ERROR_FILE_NOT_FOUND, ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_PIPE_LISTENING,
    GENERIC_READ, HANDLE, HLOCAL,
};
use ::windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW, GetSecurityInfo, SetEntriesInAclW,
    SetSecurityInfo, EXPLICIT_ACCESS_W, GRANT_ACCESS, SDDL_REVISION_1, SE_KERNEL_OBJECT, TRUSTEE_IS_SID,
    TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
};
use ::windows::Win32::Security::{
    IsWellKnownSid, WinBuiltinAdministratorsSid, WinLocalSystemSid, ACL, DACL_SECURITY_INFORMATION, NO_INHERITANCE,
    OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
};
use ::windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_APPEND_DATA, FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_GENERIC_WRITE,
    FILE_SHARE_MODE, OPEN_EXISTING, PIPE_ACCESS_INBOUND, PIPE_ACCESS_OUTBOUND, SECURITY_IDENTIFICATION,
    SECURITY_SQOS_PRESENT,
};
use ::windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId, GetNamedPipeServerProcessId,
    PeekNamedPipe, SetNamedPipeHandleState, NAMED_PIPE_MODE, PIPE_NOWAIT, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use ::windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, QueryFullProcessImageNameW, TerminateProcess, PROCESS_NAME_NATIVE,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
};

const BUFFER: u32 = 64 * 1024;
/// What the server lets `user_sid` do: read and write, but not `FILE_APPEND_DATA` (0x4), which on
/// a pipe is the right to add instances of the name and so receive other clients' connections.
const USER_ACCESS: u32 = 0x0012_019b;
/// What a client asks for on `.up`; `GENERIC_WRITE` would include that right and be refused.
const CLIENT_WRITE: u32 = FILE_GENERIC_WRITE.0 & !FILE_APPEND_DATA.0;
/// How long a client that opened `.up` has to open `.down` too.
const SECOND_HALF: Duration = Duration::from_secs(5);
const RETRY: Duration = Duration::from_millis(20);

/// One connection: what the peer sends arrives on `r`, what goes to it is written to `w`.
pub struct Duplex {
    pub r: File,
    pub w: File,
}

/// The server side of a pipe name. It always holds one unconnected instance of each half, so the
/// name stays taken for as long as the listener lives.
pub struct Listener {
    name: String,
    sddl: String,
    pending: Mutex<Pair>,
}

struct Pair {
    up: OwnedHandle,
    /// Non-blocking until a client is on it.
    down: OwnedHandle,
}

impl Pair {
    fn disconnect(&self) {
        for pipe in [&self.up, &self.down] {
            let _ = unsafe { DisconnectNamedPipe(handle(pipe)) };
        }
    }
}

impl Listener {
    /// Takes `name` (`\\.\pipe\...`); fails if anyone already has it. SYSTEM and `user_sid` (a SID
    /// or an SDDL alias such as `IU`) may connect, from this machine only. `user_sid` is also
    /// allowed to ask which executable this process runs, which `connect` needs.
    pub fn bind(name: &str, user_sid: &str) -> io::Result<Listener> {
        // First: it also rejects a `user_sid` that is not one, before it goes into the SDDL.
        allow_query(user_sid)?;
        // `OW` (the owner: SYSTEM or the administrators in production) lets a server that is not
        // SYSTEM, as in the tests, create the later instances.
        let sddl = format!("D:P(A;;GA;;;SY)(A;;GA;;;OW)(A;;{USER_ACCESS:#x};;;{user_sid})");
        let pending = Mutex::new(instances(name, &sddl, true)?);
        Ok(Listener { name: name.to_owned(), sddl, pending })
    }

    /// Waits for the next client running this executable; any other one is dropped and the wait
    /// goes on. An error is the listener's own, not a client's, and is returned.
    pub fn accept(&self) -> io::Result<Duplex> {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            match pair_up(&pending) {
                Ok(()) => break,
                Err(Failure::Client(e)) => {
                    warn!("pipe {}: dropped a client: {e}", self.name);
                    pending.disconnect();
                    thread::sleep(RETRY);
                }
                Err(Failure::Listener(e)) => {
                    pending.disconnect();
                    return Err(e);
                }
            }
        }
        // The next instances exist before these are handed out, so the name is never free.
        match instances(&self.name, &self.sddl, false) {
            Ok(next) => {
                let Pair { up, down } = std::mem::replace(&mut *pending, next);
                Ok(Duplex { r: up.into(), w: down.into() })
            }
            Err(e) => {
                pending.disconnect();
                Err(e)
            }
        }
    }
}

/// Connects to the listener on `name`, waiting up to `timeout` for it to appear or become free.
/// Fails unless the server runs this executable and the pipe belongs to SYSTEM or the
/// administrators.
pub fn connect(name: &str, timeout: Duration) -> io::Result<Duplex> {
    connect_with(name, timeout, check_owner)
}

fn connect_with(name: &str, timeout: Duration, check: fn(&File) -> io::Result<()>) -> io::Result<Duplex> {
    let deadline = Instant::now() + timeout;
    // In this order: the server waits for `.up` first.
    let (w, up_server) = open(&format!("{name}.up"), CLIENT_WRITE, deadline)?;
    check(&w)?;
    let (r, down_server) = open(&format!("{name}.down"), GENERIC_READ.0, deadline)?;
    check(&r)?;
    if up_server != down_server {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the two pipes have different servers"));
    }
    Ok(Duplex { r, w })
}

/// The process id of the client, asked on the server's read half.
pub fn client_pid(r: &File) -> io::Result<u32> {
    let mut pid = 0;
    unsafe { GetNamedPipeClientProcessId(HANDLE(r.as_raw_handle()), &mut pid) }?;
    Ok(pid)
}

/// The client's process id and a handle that can end it, however its pid is reused later. The
/// process behind the handle must run this executable.
pub fn client_process(r: &File) -> io::Result<(u32, OwnedHandle)> {
    let pid = client_pid(r)?;
    let process = unsafe {
        let h = OpenProcess(PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?;
        OwnedHandle::from_raw_handle(h.0)
    };
    check_process(&process, &image_of(unsafe { GetCurrentProcess() })?)?;
    Ok((pid, process))
}

/// Ends a process from `client_process`; nothing happens if it is gone already.
pub fn terminate(process: &OwnedHandle) {
    let _ = unsafe { TerminateProcess(handle(process), 1) };
}

/// Reads what has arrived, without waiting: `Ok(0)` when nothing has, an error once the other
/// end is gone.
pub fn read_ready(r: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut available = 0;
    unsafe { PeekNamedPipe(HANDLE(r.as_raw_handle()), None, 0, None, Some(&mut available), None) }?;
    if available == 0 {
        return Ok(0);
    }
    match r.read(buf)? {
        0 => Err(io::ErrorKind::BrokenPipe.into()),
        n => Ok(n),
    }
}

/// Fails unless SYSTEM or the administrators own the pipe: an ordinary user cannot make an
/// object theirs.
fn check_owner(pipe: &File) -> io::Result<()> {
    let mut owner = PSID::default();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        GetSecurityInfo(
            HANDLE(pipe.as_raw_handle()),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut sd),
        )
        .ok()?;
    }
    let _sd = Local(sd.0);
    if !is_trusted_owner(owner) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the pipe does not belong to the system"));
    }
    Ok(())
}

fn is_trusted_owner(sid: PSID) -> bool {
    [WinLocalSystemSid, WinBuiltinAdministratorsSid].into_iter().any(|k| unsafe { IsWellKnownSid(sid, k) }.as_bool())
}

/// Opens one half and checks its server; also returns the server's process id.
fn open(path: &str, access: u32, deadline: Instant) -> io::Result<(File, u32)> {
    let wide = wide(path);
    loop {
        // The server may learn who we are, but not act as us.
        let opened = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                access,
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                None,
            )
        };
        match opened {
            Ok(h) => {
                let file = unsafe { File::from_raw_handle(h.0) };
                let mut server = 0;
                unsafe { GetNamedPipeServerProcessId(h, &mut server) }?;
                check_image(server, &image_of(unsafe { GetCurrentProcess() })?)?;
                return Ok((file, server));
            }
            Err(e)
                if (is(&e, ERROR_PIPE_BUSY.to_hresult()) || is(&e, ERROR_FILE_NOT_FOUND.to_hresult()))
                    && Instant::now() < deadline =>
            {
                thread::sleep(RETRY)
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// Why `pair_up` did not get a client.
enum Failure {
    /// Something the client did or is: drop it and wait for another.
    Client(io::Error),
    /// The pipe or this process: waiting on would only repeat it.
    Listener(io::Error),
}

/// Waits until one client of this executable is on both halves.
fn pair_up(pair: &Pair) -> Result<(), Failure> {
    use Failure::{Client, Listener};
    let ours = image_of(unsafe { GetCurrentProcess() }).map_err(Listener)?;
    // Blocks until a client comes; "connected" means it came before the call, "no data" that it
    // has already gone again.
    if let Err(e) = unsafe { ConnectNamedPipe(handle(&pair.up), None) } {
        if is(&e, ERROR_NO_DATA.to_hresult()) {
            return Err(Client(e.into()));
        }
        if !is(&e, ERROR_PIPE_CONNECTED.to_hresult()) {
            return Err(Listener(e.into()));
        }
    }
    let client = client_of(&pair.up).map_err(Client)?;
    check_image(client, &ours).map_err(Client)?;
    let free_down = || unsafe { DisconnectNamedPipe(handle(&pair.down)) }.map_err(|e| Listener(e.into()));
    let deadline = Instant::now() + SECOND_HALF;
    loop {
        // Non-blocking: success only means the instance is listening now.
        if let Err(e) = unsafe { ConnectNamedPipe(handle(&pair.down), None) } {
            if is(&e, ERROR_PIPE_CONNECTED.to_hresult()) {
                if client_of(&pair.down).is_ok_and(|other| other == client) {
                    let blocking = PIPE_WAIT;
                    return unsafe { SetNamedPipeHandleState(handle(&pair.down), Some(&blocking), None, None) }
                        .map_err(|e| Client(e.into()));
                }
                // Someone else's `.down`: free it for the client that holds `.up`.
                free_down()?;
            } else if is(&e, ERROR_NO_DATA.to_hresult()) {
                free_down()?;
            } else if !is(&e, ERROR_PIPE_LISTENING.to_hresult()) {
                return Err(Listener(e.into()));
            }
        }
        if Instant::now() >= deadline {
            return Err(Client(io::Error::new(io::ErrorKind::TimedOut, "the client did not open both pipes")));
        }
        thread::sleep(RETRY);
    }
}

fn instances(name: &str, sddl: &str, first: bool) -> io::Result<Pair> {
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let sddl = wide(sddl);
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(sddl.as_ptr()), SDDL_REVISION_1, &mut sd, None)
    }?;
    let _sd = Local(sd.0);
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };
    let create = |half: &str, direction: FILE_FLAGS_AND_ATTRIBUTES, wait: NAMED_PIPE_MODE| {
        let path = wide(&format!("{name}.{half}"));
        let open = if first { direction | FILE_FLAG_FIRST_PIPE_INSTANCE } else { direction };
        let mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_REJECT_REMOTE_CLIENTS | wait;
        let pipe = unsafe {
            CreateNamedPipeW(
                PCWSTR(path.as_ptr()),
                open,
                mode,
                PIPE_UNLIMITED_INSTANCES,
                BUFFER,
                BUFFER,
                0,
                Some(&attributes),
            )
        };
        if pipe.is_invalid() {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedHandle::from_raw_handle(pipe.0) })
    };
    Ok(Pair {
        up: create("up", PIPE_ACCESS_INBOUND, PIPE_WAIT)?,
        down: create("down", PIPE_ACCESS_OUTBOUND, PIPE_NOWAIT)?,
    })
}

/// Lets `user_sid` open this process for `PROCESS_QUERY_LIMITED_INFORMATION` (its image path and
/// the like, nothing more). A SYSTEM process does not allow that by default, and without it a
/// user's client could not check who its server is.
fn allow_query(user_sid: &str) -> io::Result<()> {
    let text = wide(user_sid);
    let mut sid = PSID::default();
    unsafe { ConvertStringSidToSidW(PCWSTR(text.as_ptr()), &mut sid) }?;
    let _sid = Local(sid.0);
    unsafe {
        let mut old: *mut ACL = std::ptr::null_mut();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        GetSecurityInfo(
            GetCurrentProcess(),
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&mut old),
            None,
            Some(&mut sd),
        )
        .ok()?;
        let _sd = Local(sd.0);
        let entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: PROCESS_QUERY_LIMITED_INFORMATION.0,
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: NO_INHERITANCE,
            Trustee: TRUSTEE_W {
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_UNKNOWN,
                ptstrName: PWSTR(sid.0.cast()),
                ..Default::default()
            },
        };
        let mut new: *mut ACL = std::ptr::null_mut();
        SetEntriesInAclW(Some(&[entry]), Some(old), &mut new).ok()?;
        let _new = Local(new.cast());
        SetSecurityInfo(GetCurrentProcess(), SE_KERNEL_OBJECT, DACL_SECURITY_INFORMATION, None, None, Some(new), None)
            .ok()?;
    }
    Ok(())
}

/// Fails unless process `pid` runs the executable `ours` (from `image_of` this process).
fn check_image(pid: u32, ours: &[u16]) -> io::Result<()> {
    let process = unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?;
        OwnedHandle::from_raw_handle(h.0)
    };
    check_process(&process, ours)
}

/// As `check_image`, for a process opened with `PROCESS_QUERY_LIMITED_INFORMATION`.
fn check_process(process: &OwnedHandle, ours: &[u16]) -> io::Result<()> {
    let theirs = image_of(handle(process))?;
    let fold = |c: &u16| if *c < 128 { u16::from((*c as u8).to_ascii_lowercase()) } else { *c };
    if !theirs.iter().map(fold).eq(ours.iter().map(fold)) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("the peer runs {}", String::from_utf16_lossy(&theirs)),
        ));
    }
    Ok(())
}

/// The executable of a process as a device path (`\Device\...`), so that the drive letter or
/// `subst` drive it was started through does not matter.
fn image_of(process: HANDLE) -> io::Result<Vec<u16>> {
    let mut buf = vec![0u16; 32 * 1024];
    let mut len = buf.len() as u32;
    unsafe { QueryFullProcessImageNameW(process, PROCESS_NAME_NATIVE, PWSTR(buf.as_mut_ptr()), &mut len) }?;
    buf.truncate(len as usize);
    Ok(buf)
}

fn client_of(pipe: &OwnedHandle) -> io::Result<u32> {
    let mut pid = 0;
    unsafe { GetNamedPipeClientProcessId(handle(pipe), &mut pid) }?;
    Ok(pid)
}

fn handle(h: &OwnedHandle) -> HANDLE {
    HANDLE(h.as_raw_handle())
}

fn is(e: &::windows::core::Error, code: HRESULT) -> bool {
    e.code() == code
}

pub(super) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Memory to `LocalFree`.
struct Local(*mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        unsafe { LocalFree(Some(HLOCAL(self.0))) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win::user::current_sid;
    use std::io::{Read, Write};
    use std::os::windows::fs::OpenOptionsExt;
    use std::sync::Arc;

    fn name(tag: &str) -> String {
        format!(r"\\.\pipe\LocalKVM.test.{tag}.{}", std::process::id())
    }

    fn listen(name: &str) -> Arc<Listener> {
        Arc::new(Listener::bind(name, &current_sid().unwrap()).unwrap())
    }

    /// The test server is an ordinary process, so its pipes do not pass `check_owner`.
    fn connect_any_owner(name: &str) -> io::Result<Duplex> {
        connect_with(name, Duration::from_secs(20), |_| Ok(()))
    }

    fn open_up(path: &str) -> File {
        std::fs::OpenOptions::new().access_mode(CLIENT_WRITE).open(path).unwrap()
    }

    fn pair(listener: &Arc<Listener>, name: &str) -> (Duplex, Duplex) {
        let l = listener.clone();
        let server = thread::spawn(move || l.accept().unwrap());
        let client = connect_any_owner(name).unwrap();
        (server.join().unwrap(), client)
    }

    #[test]
    fn duplex_carries_both_ways_at_once() {
        let name = name("duplex");
        let (server, client) = pair(&listen(&name), &name);
        let run = |mut d: Duplex, out: u8, back: u8| {
            thread::spawn(move || {
                let writer = thread::spawn(move || {
                    d.w.write_all(&vec![out; 1 << 20]).unwrap();
                    d.w
                });
                let mut got = vec![0; 1 << 20];
                d.r.read_exact(&mut got).unwrap();
                assert!(got.iter().all(|&b| b == back));
                writer.join().unwrap();
            })
        };
        let a = run(server, 1, 2);
        let b = run(client, 2, 1);
        a.join().unwrap();
        b.join().unwrap();
    }

    #[test]
    fn read_ready_never_waits_and_sees_the_client_go() {
        let name = name("ready");
        let (mut server, mut client) = pair(&listen(&name), &name);
        assert_eq!(client_pid(&server.r).unwrap(), std::process::id());
        assert_eq!(client_process(&server.r).unwrap().0, std::process::id());
        let mut buf = [0; 8];
        assert_eq!(read_ready(&mut server.r, &mut buf).unwrap(), 0);
        client.w.write_all(b"last").unwrap();
        drop(client);
        // What was sent is still read, then the end shows.
        assert_eq!(read_ready(&mut server.r, &mut buf).unwrap(), 4);
        assert_eq!(&buf[..4], b"last");
        assert!(read_ready(&mut server.r, &mut buf).is_err());
    }

    #[test]
    fn second_bind_of_a_name_fails() {
        let name = name("second");
        let first = listen(&name);
        assert!(Listener::bind(&name, &current_sid().unwrap()).is_err());
        // Still so after a connection took an instance.
        let _connection = pair(&first, &name);
        assert!(Listener::bind(&name, &current_sid().unwrap()).is_err());
    }

    #[test]
    fn only_the_system_and_administrators_are_trusted_owners() {
        let trusted = |text: &str| {
            let text = wide(text);
            let mut sid = PSID::default();
            unsafe { ConvertStringSidToSidW(PCWSTR(text.as_ptr()), &mut sid) }.unwrap();
            let _sid = Local(sid.0);
            is_trusted_owner(sid)
        };
        assert!(trusted("SY"));
        assert!(trusted("BA"));
        assert!(!trusted("BU"));
        assert!(!trusted("IU"));
        assert!(!trusted(&current_sid().unwrap()));
    }

    #[test]
    fn a_client_with_one_half_does_not_wedge_accept() {
        let name = name("half");
        let listener = listen(&name);
        let up = format!("{name}.up");
        // Gone again before anyone accepts.
        drop(open_up(&up));
        let _first = pair(&listener, &name);
        // Holds `.up` and never opens `.down`.
        let _held = open_up(&up);
        let (mut server, mut client) = pair(&listener, &name);
        client.w.write_all(b"ok").unwrap();
        let mut got = [0; 2];
        server.r.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"ok");
    }
}

//! Touching the user's files from the engine the service started as SYSTEM: `%APPDATA%\local-kvm`
//! is read and written while impersonating the session's user, so that a link planted there
//! cannot make SYSTEM overwrite some other file.

use std::io;

#[cfg(all(windows, test))]
pub(super) use imp::current_sid;
#[cfg(windows)]
#[allow(unused_imports)] // used by the `--engine` and `--service` modes (Task 6)
pub use imp::{impersonate_session, session_sid};

/// Runs `f` as the user stored by `impersonate_session`, or plainly when none is stored (and
/// always on macOS). If that user cannot be impersonated, `f` does not run at all.
/// Threads that `f` starts do not inherit the impersonation.
pub fn as_user<T>(f: impl FnOnce() -> T) -> io::Result<T> {
    #[cfg(windows)]
    let _guard = imp::Impersonation::enter()?;
    Ok(f())
}

#[cfg(windows)]
mod imp {
    use std::cell::Cell;
    use std::io;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::sync::{Mutex, PoisonError};

    use ::windows::core::PWSTR;
    use ::windows::Win32::Foundation::{LocalFree, HANDLE, HLOCAL};
    use ::windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use ::windows::Win32::Security::{
        GetTokenInformation, ImpersonateLoggedOnUser, RevertToSelf, TokenUser, TOKEN_USER,
    };
    use ::windows::Win32::System::RemoteDesktop::WTSQueryUserToken;

    static TOKEN: Mutex<Option<OwnedHandle>> = Mutex::new(None);

    thread_local! {
        /// This thread is impersonating: an inner `as_user` must not revert it early.
        static ACTIVE: Cell<bool> = const { Cell::new(false) };
    }

    /// Stores the token of the user logged on to `session`, for `as_user`. Only SYSTEM may ask.
    /// A failure leaves an earlier token in place.
    #[allow(dead_code)] // called by the `--engine` mode (Task 6)
    pub fn impersonate_session(session: u32) -> io::Result<()> {
        let token = session_token(session)?;
        *TOKEN.lock().unwrap_or_else(PoisonError::into_inner) = Some(token);
        Ok(())
    }

    /// The SID (`S-1-5-...`) of the user logged on to `session`. Only SYSTEM may ask.
    #[allow(dead_code)] // called by the `--engine` mode (Task 6)
    pub fn session_sid(session: u32) -> io::Result<String> {
        token_sid(&session_token(session)?)
    }

    fn session_token(session: u32) -> io::Result<OwnedHandle> {
        let mut token = HANDLE::default();
        unsafe {
            WTSQueryUserToken(session, &mut token)?;
            Ok(OwnedHandle::from_raw_handle(token.0))
        }
    }

    fn token_sid(token: &OwnedHandle) -> io::Result<String> {
        let token = HANDLE(token.as_raw_handle());
        let mut len = 0;
        // Fails, and only reports the size needed.
        let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut len) };
        // u64s, for the alignment of TOKEN_USER.
        let mut buf = vec![0u64; (len as usize).div_ceil(8).max(8)];
        let size = (buf.len() * 8) as u32;
        unsafe {
            GetTokenInformation(token, TokenUser, Some(buf.as_mut_ptr().cast()), size, &mut len)?;
            let user = &*buf.as_ptr().cast::<TOKEN_USER>();
            let mut text = PWSTR::null();
            ConvertSidToStringSidW(user.User.Sid, &mut text)?;
            let sid = text.to_string();
            LocalFree(Some(HLOCAL(text.0.cast())));
            sid.map_err(io::Error::other)
        }
    }

    #[cfg(test)]
    pub fn current_sid() -> io::Result<String> {
        use ::windows::Win32::Security::TOKEN_QUERY;
        use ::windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        let mut token = HANDLE::default();
        let token = unsafe {
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
            OwnedHandle::from_raw_handle(token.0)
        };
        token_sid(&token)
    }

    /// The calling thread impersonates the stored user until this is dropped.
    pub struct Impersonation;

    impl Impersonation {
        /// None when there is nothing to do: no token stored, or already impersonating.
        pub fn enter() -> io::Result<Option<Impersonation>> {
            if ACTIVE.get() {
                return Ok(None);
            }
            let token = TOKEN.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(token) = token.as_ref() else { return Ok(None) };
            unsafe { ImpersonateLoggedOnUser(HANDLE(token.as_raw_handle())) }?;
            ACTIVE.set(true);
            Ok(Some(Impersonation))
        }
    }

    impl Drop for Impersonation {
        fn drop(&mut self) {
            // A SYSTEM thread stuck as the user, or believed to be SYSTEM again when it is
            // not, must not carry on.
            if unsafe { RevertToSelf() }.is_err() {
                std::process::abort();
            }
            ACTIVE.set(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn as_user_without_a_token_just_runs() {
        assert_eq!(as_user(|| 7).unwrap(), 7);
    }
}

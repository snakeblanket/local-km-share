//! Supervision support: machine-readable status lines and graceful shutdown.
//!
//! When the GUI launches the engine it passes `--supervised`. The engine then
//! * prints `@status:<state>` lines on stderr (parsed by the GUI), and
//! * exits cleanly when its stdin closes (GUI pressed Stop, or the GUI died),
//!   releasing held keys/buttons and unlocking the cursor first.
//!
//! The same cleanup runs on Ctrl+C / SIGTERM in every mode.

use std::io::Read;
use std::process;
use std::sync::Mutex;
use std::thread;

type ExitHook = Box<dyn Fn() + Send>;
static ON_EXIT: Mutex<Vec<ExitHook>> = Mutex::new(Vec::new());

/// States: waiting, connected, remote, local.
pub fn emit(state: &str) {
    eprintln!("@status:{state}");
}

/// Registers cleanup to run before a supervised shutdown.
pub fn on_exit(f: impl Fn() + Send + 'static) {
    ON_EXIT.lock().unwrap().push(Box::new(f));
}

pub fn watch_stdin_for_shutdown() {
    let _ = thread::Builder::new().name("supervisor".into()).spawn(|| {
        let mut buf = [0u8; 64];
        let mut stdin = std::io::stdin();
        while matches!(stdin.read(&mut buf), Ok(n) if n > 0) {}
        shutdown(0);
    });
}

/// Ctrl+C, SIGTERM and SIGHUP (and the console close events on Windows) run the same
/// cleanup as a supervised stop, so killing a CLI engine never leaves keys held on the client.
pub fn handle_termination_signals() {
    if let Err(e) = ctrlc::set_handler(|| shutdown(130)) {
        log::warn!("cannot install the Ctrl+C handler: {e}");
    }
}

/// Runs the registered cleanup once, then exits. A second caller waits on the lock and
/// finds the hooks already taken.
fn shutdown(code: i32) -> ! {
    // Held across the cleanup so a concurrent caller cannot exit before it is done.
    let mut hooks = ON_EXIT.lock().unwrap_or_else(|e| e.into_inner());
    for f in std::mem::take(&mut *hooks) {
        f();
    }
    process::exit(code);
}

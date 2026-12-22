# Windows Service Mode Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** On Windows, keyboard and mouse keep working in elevated windows, UAC prompts and the lock screen, in both directions.

**Architecture:** A SYSTEM service starts the engine (same exe) in the console session with a SYSTEM token, Mouse Without Borders style. Clipboard and file transfer move to a user-level helper process the GUI starts. GUI, engine and helper talk over named pipes; with service mode off the app runs as it does today.

**Tech Stack:** Rust 2021, `windows` 0.62, `windows-service` 0.8 (new, Windows only), `postcard`, Inno Setup 6.

**Spec:** `docs/superpowers/specs/2026-12-22-windows-service-mode-design.md`

## Global Constraints

- macOS behavior and the network protocol (`protocol::VERSION` = 10, `Msg`) do not change.
- Console session only. No RDP, no pre-login screen, no `SendSAS`, no code signing.
- The app user is a local administrator. Install path: `Program Files\Local KVM`.
- The SYSTEM engine never touches user files other than `%APPDATA%\local-kvm`, and only while impersonating the user.
- Pipes: access for SYSTEM and the console user only, `PIPE_REJECT_REMOTE_CLIENTS`, and both ends check that the peer process image is the installed `local-kvm.exe`.
- Settings toggle text: `관리자 권한 창과 잠금 화면에서도 조작` / `Also control admin windows and the lock screen`. Default on.
- New branch `feature/windows-service-mode`. No `Co-Authored-By` trailer in commits.
- Every task ends with all of these passing:
  - `cargo test --locked`
  - `cargo clippy --all-targets --locked -- -D warnings`
  - `cargo clippy --target x86_64-pc-windows-gnu --all-targets --locked -- -D warnings`
- Development is on macOS: `#[cfg(windows)]` tests only run on CI (`windows-latest`). Keep every decision that can be pure in a cross-platform function and test it there.

## Review Focus

1. A UAC prompt appears while a key or button is held (a drag, Alt+Tab): nothing stays stuck on either computer. (Task 4)
2. The helper dies or is not up yet during a file transfer: the batch ends as `Failed{reason:"not_connected"}`, mouse and keyboard keep working. (Task 2)
3. The portable exe, or a stopped service, with the toggle on: the app runs in user mode and says why. (Task 7)
4. A Korean or spaced Windows user name in the config and exe paths: service, engine and helper still start. (Task 6)
5. A second start request while an engine runs, or one from a non-console session: never two engines. (Task 6)

## File Structure

| File | Responsibility |
|---|---|
| `src/share.rs` (new) | Clipboard + file transfer behind one command/output interface |
| `src/helper.rs` (new) | Engine<->helper frames; helper process main; engine-side remote backend |
| `src/ipc.rs` | GUI<->engine lines over any reader/writer |
| `src/win/mod.rs`, `pipe.rs`, `user.rs`, `desktop.rs`, `service.rs` (new) | Windows pipes, impersonation, desktop following, SCM service |
| `src/svcpolicy.rs` (new) | Pure service decisions and command lines |
| `src/peer.rs`, `src/platform/windows.rs`, `src/input.rs` | Use `share`, handle desktop changes |
| `src/gui/engine.rs`, `model.rs`, `settings.rs`, `i18n.rs` | Choose service or child engine, run the helper, toggle |
| `src/main.rs`, `src/config.rs`, `src/identity.rs` | New modes, impersonated config I/O |
| `installer/windows/LocalKVM.iss` | Machine-wide install, service, firewall, old-install removal |

---

### Task 1: Put clipboard and files behind `share`

A refactor with no behavior change: `Peer` stops holding `ClipSync` and `FileSync` directly.

**Files:**
- Create: `src/share.rs`
- Modify: `src/peer.rs` (fields `clip`/`files`, `Peer::new`, `connected`, `on_msg`, `on_blob`, `send_files`, `set_sharing`, `disconnect`, `start_forwarding`, `EngineLink` impl), `src/main.rs`

**Interfaces:**
- Produces:
  - `pub enum ShareCmd { Enabled(bool), Link(bool), Side(bool), Reset, Push, Peer(Msg), Abort(String), SendFiles { paths: Vec<String>, folder: bool, paused: bool }, CancelFiles }` (`Serialize + Deserialize`)
  - `pub enum ShareOut { ToPeer(Msg), Event(ipc::Event) }`
  - `pub trait Share: Send + Sync { fn send(&self, cmd: ShareCmd); }`
  - `pub struct LocalShare`; `LocalShare::new(clipboard_on: bool, out: Sender<ShareOut>) -> LocalShare`, implements `Share`
  - `Peer::new(settings, events, share: Arc<dyn Share>)`; `Peer::share_out(&self, out: ShareOut)` sends `ToPeer` on the current link (dropped when none) and forwards `Event`.
- `LocalShare` owns the `ClipHooks` wiring now in `Peer::new`. `Link(false)` means no link: `SendFiles` then behaves as today's `link: None`. `Abort` reasons map back to the `&'static str` values `"not_connected"`, `"paused"`, `"cancelled"`.
- `Peer` keeps its own `clipboard_on: AtomicBool` for `offer_refusal`.

- [ ] **Step 1: Failing tests** in `src/share.rs`

```rust
#[test]
fn send_without_link_reports_not_connected() {
    let (tx, rx) = mpsc::channel();
    let s = LocalShare::new(true, tx);
    s.send(ShareCmd::SendFiles { paths: vec!["/nope".into()], folder: false, paused: false });
    let out = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(out, ShareOut::Event(Event::Batch { result: BatchResult::Failed { reason }, .. }) if reason == "not_connected"));
}

#[test]
fn disabled_clipboard_refuses_an_image() {
    let (tx, rx) = mpsc::channel();
    let s = LocalShare::new(false, tx);
    s.send(ShareCmd::Link(true));
    s.send(ShareCmd::Peer(Msg::BlobStart { id: 1, kind: BlobKind::ClipboardImage, len: 10 }));
    assert!(matches!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), ShareOut::ToPeer(Msg::BlobCancel { id: 1 })));
}
```

- [ ] **Step 2:** `cargo test share::` fails: `LocalShare` not found.
- [ ] **Step 3:** Implement. The `route` function and its tests move from `peer.rs` to `share.rs`. Two forwarder threads turn the `Sender<Msg>` / `Sender<Event>` that `ClipSync`/`FileSync` expect into `ShareOut`.
- [ ] **Step 4:** All three global commands pass.
- [ ] **Step 5:** Commit `refactor: put clipboard and file transfer behind a share interface`.

---

### Task 2: Helper protocol and remote share

**Files:**
- Create: `src/helper.rs`
- Modify: `src/main.rs`

**Interfaces:**
- Consumes: Task 1 `Share`, `ShareCmd`, `ShareOut`, `LocalShare`.
- Produces:
  - `pub fn write_frame<T: Serialize>(w: &mut impl Write, v: &T) -> io::Result<()>`, `pub fn read_frame<T: DeserializeOwned>(r: &mut impl Read) -> io::Result<T>`: `u32` LE length + postcard, max `protocol::MAX_FRAME + 64` (a relayed `Msg` plus the `ShareCmd` tag).
  - `pub fn run_helper(r: impl Read + Send + 'static, w: impl Write + Send + 'static, clipboard_on: bool) -> io::Result<()>`: drives a `LocalShare`, returns at EOF.
  - `pub struct RemoteShare`; `RemoteShare::new(out: Sender<ShareOut>) -> Arc<RemoteShare>`, `attach(&self, r, w)`, implements `Share`.
- `ipc::Event` is internally tagged, which postcard cannot decode: on the wire `ShareOut::Event` is a JSON string.
- `RemoteShare` remembers the last `Enabled`, `Link`, `Side` and replays them on `attach`. While detached, `SendFiles` emits `Batch{Failed "not_connected"}` and other commands are dropped. On helper EOF it tracks batches it saw (`Event::Batch` not yet received for an `Event::File`) and emits `Failed "not_connected"` for each, and sends `Msg::FilesCancel` for batch ids it relayed.

- [ ] **Step 1: Failing tests**

```rust
#[test] fn frame_round_trip_and_oversize()   // ShareCmd::Peer(Msg::Key{vk:65,down:true}) round-trips; a length prefix of MAX_FRAME+65 is Err(InvalidData)
#[test] fn remote_without_helper_fails_send() // SendFiles before attach -> Event::Batch Failed "not_connected"
#[test] fn attach_replays_state()             // send Enabled(false), Side(true), Link(true); attach; the first three frames read are exactly those
#[test] fn helper_death_fails_open_batch()    // deliver a FilesOffer and a File progress event, then drop the helper end -> Batch Failed "not_connected" and ToPeer(FilesCancel)
#[test] fn event_survives_the_wire()          // an Event::Batch written by run_helper arrives equal on the engine side
```
Use `std::io::pipe()` for the transport.

- [ ] **Step 2:** `cargo test helper::` fails.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Global commands pass.
- [ ] **Step 5:** Commit `feat: helper process protocol for clipboard and files`.

---

### Task 3: GUI<->engine IPC over any stream

**Files:**
- Modify: `src/ipc.rs`, `src/main.rs`

**Interfaces:**
- Produces: `ipc::set_output(w: Box<dyn Write + Send>)` (default stdout; `emit` writes there); `ipc::commands_from(r: impl BufRead + Send + 'static) -> Receiver<Command>` (same EOF behavior as `commands()`, which now calls it with stdin); `ipc::LogWriter` implementing `Write`, which appends whole lines to the same output so log lines never split an event line (for `env_logger::Target::Pipe`).

- [ ] **Step 1: Failing tests:** `emit_goes_to_the_set_output` (a shared `Vec<u8>` receives `{"type":"Unpaired"}\n`); `log_writer_keeps_lines_whole` (write `"a"`, emit, write `"b\n"` -> the event line comes first, then `ab`).
- [ ] **Step 2:** Run, expect compile failure.
- [ ] **Step 3:** Implement with one `Mutex<Option<Box<dyn Write + Send>>>`.
- [ ] **Step 4:** Global commands pass.
- [ ] **Step 5:** Commit `refactor: let engine IPC use any stream`.

---

### Task 4: Follow the input desktop

**Files:**
- Create: `src/win/mod.rs`, `src/win/desktop.rs`
- Modify: `src/platform/windows.rs` (`run_hook`, `send`, `set_cursor_pos`), `src/input.rs` (`HookHandler`), `src/peer.rs`, `src/main.rs`

**Interfaces:**
- Produces: `HookHandler::on_desktop_changed(&self)` (default no-op); `win::desktop::follow(enable: bool)` (off unless the engine was started by the service); `win::desktop::attach_current_thread()`; `win::desktop::generation() -> u64`; in `peer.rs`, `struct Sent { keys: HashSet<u16>, buttons: HashSet<Button> }` in `HookState` and `fn release_sent(sent: &mut Sent) -> Vec<Msg>`.

- [ ] **Step 1: Failing tests** in `peer.rs`

```rust
#[test]
fn desktop_change_releases_what_was_forwarded() {
    let mut s = Sent::default();
    s.keys.insert(0x12);
    s.buttons.insert(Button::Left);
    let msgs = release_sent(&mut s);
    assert!(msgs.contains(&Msg::Key { vk: 0x12, down: false }));
    assert!(msgs.contains(&Msg::MouseButton { button: Button::Left, down: false }));
    assert!(s.keys.is_empty() && s.buttons.is_empty());
    assert!(release_sent(&mut s).is_empty());
}
```

- [ ] **Step 2:** Run, expect compile failure.
- [ ] **Step 3:** Implement. `on_forwarding` records what it sends. `Peer::on_desktop_changed`: FORWARDING -> send `release_sent`, clear `local_keys`/`local_buttons`/`mods`, `platform::lock_cursor()` again; CONTROLLED -> `release_injected()`; LOCAL -> clear `local_keys`/`local_buttons`/`mods`.
- [ ] **Step 4:** Windows side. A watcher thread polls `OpenInputDesktop` + `GetUserObjectInformationW(UOI_NAME)` every 100 ms and bumps `generation` on a change. `run_hook` with following on: loop { new thread; `SetThreadDesktop` to the input desktop; install both hooks; pump until the watcher posts `WM_QUIT`; unhook; call `on_desktop_changed` }. A hooked thread cannot change desktops, so each round is a new thread. `attach_current_thread` compares a thread-local generation and calls `SetThreadDesktop` only when stale; `send` and `set_cursor_pos` call it. Failure to open the desktop is retried, never fatal.
- [ ] **Step 5:** Global commands pass.
- [ ] **Step 6:** Commit `feat: follow the Windows input desktop`.

---

### Task 5: Windows pipes and impersonated config I/O

**Files:**
- Create: `src/win/pipe.rs`, `src/win/user.rs`
- Modify: `src/config.rs` (`Settings::load`, `write_atomic`), `src/identity.rs` (`load_or_create`), `Cargo.toml` (`windows` features: `Win32_Security`, `Win32_Security_Authorization`, `Win32_System_Pipes`, `Win32_Storage_FileSystem`, `Win32_System_RemoteDesktop`)

**Interfaces:**
- Produces:
  - `pub struct Duplex { pub r: File, pub w: File }`
  - `pipe::Listener::bind(name: &str, user_sid: &str) -> io::Result<Listener>`, `Listener::accept(&self) -> io::Result<Duplex>` (rejects a client whose image is not `current_exe()`)
  - `pipe::connect(name: &str, timeout: Duration) -> io::Result<Duplex>` (checks the server image the same way)
  - `user::impersonate_session(session: u32) -> io::Result<()>` stores that session's token; `user::as_user<T>(f: impl FnOnce() -> T) -> T` runs `f` impersonating it, or plainly when none is stored and on macOS.
- A `Duplex` is **two one-way pipes** (`<name>.up`, `<name>.down`): a synchronous pipe handle serializes reads and writes, so one duplex handle shared by a reader and a writer thread deadlocks.
- SDDL: `D:P(A;;GA;;;SY)(A;;GRGW;;;<user_sid>)`; `FILE_FLAG_FIRST_PIPE_INSTANCE`, `PIPE_REJECT_REMOTE_CLIENTS`; client opens with `SECURITY_IDENTIFICATION`.

- [ ] **Step 1: Failing tests** (`#[cfg(windows)]`): `duplex_carries_both_ways_at_once` (two threads each write 1 MiB while the other side reads); `second_bind_of_a_name_fails`. Cross-platform: `as_user_without_a_token_just_runs`.
- [ ] **Step 2:** `cargo test as_user` fails.
- [ ] **Step 3:** Implement; wrap the three config/identity I/O sites in `as_user`.
- [ ] **Step 4:** Global commands pass.
- [ ] **Step 5:** Commit `feat: named pipes and impersonated config access on Windows`.

---

### Task 6: The service and the new process modes

**Files:**
- Create: `src/svcpolicy.rs`, `src/win/service.rs`
- Modify: `src/main.rs`, `Cargo.toml` (`windows-service = "0.8"` under `cfg(windows)`)

**Interfaces:**
- Consumes: `pipe`, `user::impersonate_session`, `desktop::follow`, `ipc::set_output`/`commands_from`/`LogWriter`, `RemoteShare`, `run_helper`.
- Produces:
  - `svcpolicy::decide(running: Option<u32>, requester: u32, console: u32) -> Decision` with `enum Decision { Start, Replace, Refuse }`
  - `svcpolicy::engine_cmdline(exe: &str, session: u32, config: &str) -> String`
  - Names: service `LocalKVM`; control pipe `\\.\pipe\LocalKVM.control`; per session `\\.\pipe\LocalKVM.engine.<session>` and `\\.\pipe\LocalKVM.helper.<session>`
  - CLI: `--service`; `--engine --session <n> --config <path>`; `--helper --session <n>` (each handled before the `Cli::parse` path, like `--check-permissions`)
  - Control protocol, one JSON line each way: request `"start"`, reply `{"ok":true}` or `{"ok":false,"error":"..."}`. The engine lives while the control connection stays open.
- The service takes nothing from the client but the request: the session comes from `GetNamedPipeClientProcessId` + `ProcessIdToSessionId`, the config path from that session user's token (`WTSQueryUserToken` + `FOLDERID_RoamingAppData` + `local-kvm\config.toml`).
- Engine token: that of `winlogon.exe` in the target session, `DuplicateTokenEx` -> `CreateProcessAsUserW` with `lpDesktop = "winsta0\\default"`, `CREATE_NO_WINDOW`, inside a kill-on-close job object. End it on control EOF, on logoff, and when the console session changes.
- Engine mode: `impersonate_session` first, then listen on both pipes (GUI must connect within 10 s or exit), `desktop::follow(true)`, `RemoteShare`; the helper may attach and re-attach at any time. It never constructs `LocalShare`.

- [ ] **Step 1: Failing tests** in `svcpolicy.rs`

```rust
#[test]
fn one_engine_for_the_console_session_only() {
    assert_eq!(decide(None, 1, 1), Decision::Start);
    assert_eq!(decide(None, 2, 1), Decision::Refuse);
    assert_eq!(decide(Some(1), 1, 1), Decision::Refuse);
    assert_eq!(decide(Some(1), 2, 2), Decision::Replace);
}

#[test]
fn cmdline_quotes_spaces_and_korean() {
    assert_eq!(
        engine_cmdline(r"C:\Program Files\Local KVM\local-kvm.exe", 2, r"C:\Users\홍 길동\AppData\Roaming\local-kvm\config.toml"),
        r#""C:\Program Files\Local KVM\local-kvm.exe" --engine --session 2 --config "C:\Users\홍 길동\AppData\Roaming\local-kvm\config.toml""#
    );
}
```

- [ ] **Step 2:** Run, expect compile failure.
- [ ] **Step 3:** Implement `svcpolicy`, then `win::service` (`windows_service::define_windows_service!`, accept Stop and SessionChange) and the three modes in `main.rs`. Use the UTF-16 APIs throughout.
- [ ] **Step 4:** Global commands pass.
- [ ] **Step 5:** Commit `feat: Windows service that runs the engine as SYSTEM`.

---

### Task 7: GUI uses the service

**Files:**
- Modify: `src/gui/engine.rs`, `src/gui/mod.rs`, `src/gui/model.rs`, `src/gui/settings.rs`, `src/gui/i18n.rs`, `src/config.rs` (`Settings`, `Prefs`)

**Interfaces:**
- Consumes: `pipe::connect`, the control protocol, `--helper`.
- Produces:
  - `Settings::service_mode: bool`, serde default `true`, carried in `Prefs`
  - `EngineProcess::spawn(..)` keeps its signature and gains `service: bool` as last argument; `exited() -> Option<String>` (the reason); `fallback() -> Option<&str>` (why service mode was not used)
  - `fn choose_mode(windows: bool, wanted: bool, connect: impl FnOnce() -> Result<(), String>) -> (bool, Option<String>)`
- Service mode: connect control pipe, request `start`, connect engine pipe (same `pump`), spawn `--helper --session <n>` as a child and respawn it if it exits (`RestartPolicy`, separate instance). `stop()` closes the pipes, then kills the helper after the same 1.5 s grace.
- Changing the toggle restarts the engine. The fallback reason is added to the log view and shown under the toggle. Toggle is hidden on macOS.

- [ ] **Step 1: Failing tests**

```rust
#[test]
fn service_mode_falls_back_with_a_reason() {
    assert_eq!(choose_mode(true, true, || Ok(())), (true, None));
    assert_eq!(choose_mode(true, true, || Err("not installed".into())), (false, Some("not installed".into())));
    assert_eq!(choose_mode(true, false, || panic!()), (false, None));
    assert_eq!(choose_mode(false, true, || panic!()), (false, None));
}
```
and in `config.rs`: `old_config_defaults_to_service_mode` (`toml::from_str::<Settings>("")?.service_mode` is true).

- [ ] **Step 2:** Run, expect failure.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Global commands pass. Run the app on macOS (`cargo run`): settings look and behave as before, no new toggle.
- [ ] **Step 5:** Commit `feat: run the engine through the service from the GUI`.

---

### Task 8: Installer and docs

**Files:**
- Modify: `installer/windows/LocalKVM.iss`, `README.md`, `README.ko.md`, `SECURITY.md`

- [ ] **Step 1: Installer.** `PrivilegesRequired=admin`, `DefaultDirName={autopf}\Local KVM`, `UsePreviousAppDir=no`; same `AppId`. `PrepareToInstall` stops the `LocalKVM` service if present. After files: `sc create LocalKVM binPath= "\"{app}\local-kvm.exe\" --service" start= auto` (or `sc config` on upgrade), `sc start LocalKVM`, and the firewall rule exactly as `gui::sys::firewall_cmdline` writes it. Uninstall: stop and delete the service, delete the firewall rule. Launch entries keep `runasoriginaluser`.
- [ ] **Step 2: Remove the old per-user install** by deleting it directly (its files under `{localappdata}\Programs\Local KVM`, its `HKCU` uninstall key, its Start menu and desktop shortcuts). Do not run its uninstaller: it `taskkill /T`s `local-kvm.exe`, which can take down this setup when the app's updater started it. If the `HKCU ...\Run` value `LocalKVM` exists, rewrite it to the new path. `%APPDATA%\local-kvm` is left alone.
- [ ] **Step 3: Docs.** In both READMEs: what service mode does, the toggle, the UAC prompt on install and update, and the manual checklist's known limits (pre-login, Ctrl+Alt+Del, RDP). In `SECURITY.md`: the three risks from the spec.
- [ ] **Step 4:** Global commands pass. Push the branch only when the user asks; CI then builds the installer (`windows-installer` job) and runs the Windows tests.
- [ ] **Step 5:** Commit `feat: install the service machine-wide`.

---

## Manual verification on a Windows PC (user)

With the CI installer, from the spec: (1) elevated terminal in front, both directions; (2) press a UAC button; (3) unlock the lock screen; (4) copy/paste text, image, files and "Send files"; (5) log off, switch user, sleep and resume; (6) upgrade from 0.7.0, then uninstall. Also: Task Manager shows the engine as SYSTEM and the helper as the user; turning the toggle off restores today's behavior.

Tasks 4 to 7 contain Windows code that compiles here but has never run until this checklist. Expect fixes.

# New GUI: Onboarding, Menu-Bar Menu and Settings Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace the placeholder settings window with an app a non-developer can install and use alone. It needs:
- a 4-step first-run guide (permissions → find devices → connection code → layout);
- a menu-bar/tray menu for everyday use;
- a settings window (layout, keyboard, general, troubleshooting);
- new icons;
- Korean and English text.

**Architecture:** The GUI stays the parent process and runs this same binary as the engine (`--config <path> --supervised`). The two talk through the JSON-line IPC from plan 1, which this plan extends. All GUI logic lives in a pure, tested `Model`: engine events and user actions go in; the screen state and the engine commands to send come out. egui only draws the `Model` and turns clicks into `Action`s. Only the engine writes `config.toml` while it runs. The GUI sends preference changes as `Command::UpdatePrefs`.

**Tech Stack:**
- Rust 2021
- eframe/egui 0.38 (glow)
- tray-icon 0.28 (muda menus)
- serde_json
- sys-locale, for the system language
- tiny-skia, a dev-dependency used only by the icon generator
- embed-resource, a build-dependency for the Windows exe icon
- macOS CoreGraphics/ApplicationServices FFI
- Win32 `ShellExecuteW`

**Spec:** `docs/superpowers/specs/2026-12-06-onboarding-ui-design.md`. Visual direction: `.superpowers/brainstorm/37250-1796486125/content/chosen-direction.html`. Engine background: `docs/superpowers/plans/2026-12-06-engine-v6-pairing-encryption.md`, already implemented on branch `engine-v6`.

**Branch:** continue on `engine-v6`. It is merged into `main` only after this plan is done, and only with the user's go-ahead.

## Global Constraints

- Single executable. No arguments = GUI. `--config <path> --supervised` = engine. New: `--check-permissions` prints one JSON line and exits. The CLI/headless mode stays removed.
- Bundle ID `kr.bainble.lkvm` (never change it).
- Config files stay where they are:
  - macOS `~/Library/Application Support/local-kvm/`
  - Windows `%APPDATA%\local-kvm\`
  - Files: `config.toml` and `identity.key`.
- **While an engine child process runs, the GUI never writes `config.toml`.** Preference changes go as `Command::UpdatePrefs`. The GUI may write `config.toml` only while no engine runs, and then it re-reads `peer` from disk first, so the engine's record is never overwritten.
- Windows exe is cross-built on macOS with mingw (`scripts/build-windows.sh`). Every new crate and Win32 feature must build for `x86_64-pc-windows-gnu`.
- Layout is 4 edges only. A drop snaps to the nearest of left/right/top/bottom; there is no offset along the edge.
- The connection-code screen appears only while the user has "새 기기 연결" (new device) open on that machine. This is the guide's step 2, or the same screen opened from settings. The GUI turns pairing mode on only while that screen is shown.
- One trusted peer. Pairing a different device when one is stored first asks "기존 {name} 연결을 해제하고 바꿀까요?" (disconnect {name} and switch?).
- The trust-broken state shows "다시 연결 필요" (reconnect needed) and a [다시 연결] (reconnect) action. The GUI never retries silently.
- Languages are Korean and English. The default follows the system language; the user can override it in settings (`language = "system" | "ko" | "en"`).
- macOS app runs as a menu-bar app (`LSUIElement`), with no Dock icon.
- Menu-bar icons are template images (black + alpha). Windows tray icons are colored, so they stay visible on light and dark taskbars.
- Accent color `#4A8CF0`, matching the mockup. Follow the system light/dark theme. Corner radius 8, spacing on a 4-px grid.
- Keep the engine's safety behavior: Ctrl+Alt+Shift+Q, release on disconnect, and release when stdin closes.
- Deferred items from plan 1 that this plan closes:
  - show the device ID next to discovered names;
  - code format validation;
  - the GUI status mapping hiding states;
  - `load_error` never cleared;
  - ReloadSettings not refreshing the mDNS name or the clipboard flag;
  - the GUI and the engine sharing the `config.toml.tmp` name;
  - a hint for the "Connecting forever after the peer reinstalled" case (M5).

## Decisions made in this plan (builder's calls; the user can overrule)

- **Everyday UI is the native tray/menu-bar menu, not a custom popover panel.**
  - Why: tray-icon's native menus open reliably on both OSes and follow the OS look and accessibility.
  - What it costs: the mini layout picture from the mockup is only in the settings window, not in the menu.
  - Cost if wrong: one more task later, to draw an egui popover anchored at the tray icon's position.
- **Permissions are checked by spawning `--check-permissions`.** macOS reports an Input Monitoring grant only to processes started after the grant. Cost: one short-lived child process every 1.5 s, only while the permissions step is shown.
- **Prefs travel as `Command::UpdatePrefs`; the engine is the only writer of `config.toml` while it runs.**
  - This replaces `ReloadSettings`, which raced the engine's own writes and never refreshed the mDNS name or the clipboard flag.
- **The Keyboard tab also holds the mouse settings** (scroll inversion, edge inset), as "키보드·마우스" (keyboard and mouse), so there is no fifth tab.
- **Hostnames are not accepted in manual address entry; only IP addresses are.** The engine resolves no names. Cost: a user who knows only "pc.local" uses the discovered list instead.
- **Windows builds with the GUI subsystem**, so no console window flashes on double-click. Running the exe from a terminal then prints nothing. This is acceptable: there is no CLI mode.

## Review Focus

1. **The engine dies or is killed mid-session.** The GUI must not keep showing "연결됨" (connected) or a stale code screen. Expected:
   - it restarts the engine (at most 3 times in 60 s), then shows the error under 문제 해결 (troubleshooting);
   - pairing UI resets;
   - the discovered list empties.
   Covered by the `engine_exit_resets_state` and `restart_policy` tests in Task 2.
2. **The user closes the window (red X / Alt+F4) while a pairing is in progress, on either side.** Expected:
   - pairing mode goes off and a dial in progress is cancelled (`CancelPair`);
   - the other side sees "cancelled" or "rejected", not a hang until the 120-s timeout.
   Covered by `close_during_pairing_cancels` in Task 2.
3. **The app is launched a second time** (double-click, or login item plus a manual start). Expected: no second engine fights for port 24800; the running instance shows its window. Covered by `second_instance_signals_first` in Task 3.
4. **A preference changes while the engine is running, then again while it is not.** Expected: never two writers, and never a lost peer record. Covered by `prefs_route_by_engine_state` in Task 2 and by the `update_prefs_*` tests in Task 1.
5. **A pasted or typed code contains spaces, dashes, full-width digits or letters, or is more than 6 digits.** Expected: only ASCII digits are kept, at most 6; the code is submitted exactly once when the 6th digit arrives; a wrong code clears the boxes. Covered by `code_input_filter` and `submit_once` in Task 2.

---

## File Structure

| File | Responsibility |
|---|---|
| `src/ipc.rs` | Modify. Add `Event::Ready`; add `peer_name` to `PairCode`; add `Command::CancelPair` and `Command::UpdatePrefs`; remove `ReloadSettings`. |
| `src/config.rs` | Modify. Add `Language`, `Settings.language`, `Prefs` (all settings except `peer`) and a unique temp name in `write_atomic`. |
| `src/conn.rs` | Modify. Emit `Ready`; handle `CancelPair` and `UpdatePrefs` (persist, rename mDNS, clipboard live). |
| `src/discovery.rs` | Modify. Add `Discovery::rename`. |
| `src/clipboard.rs`, `src/peer.rs` | Modify. Turn clipboard sharing on and off live (`EngineLink::set_clipboard`). |
| `src/platform/{mod,macos,windows}.rs` | Modify. Add `permission_status()`, `request_permission(Perm)` and `open_permission_settings(Perm)`. |
| `src/main.rs` | Modify. Add the `--check-permissions` fast path. |
| `src/gui/mod.rs` | Create; replaces `src/gui.rs`. The eframe app shell: window show/hide/size per screen, drains events into the `Model`, sends commands, tray wiring. |
| `src/gui/model.rs` | Create. The pure `Model`: `apply(Event)`, `act(Action) -> Vec<Command>`, `tick(now)`, view helpers. |
| `src/gui/engine.rs` | Create. Child process: spawn, stop, send command lines, parse output lines, restart policy. |
| `src/gui/i18n.rs` | Create. `Lang`, the `T` text keys (ko/en), `fill`, the pair-error mapping, the locale mapping. |
| `src/gui/sys.rs` | Create. Permission probe via child process, autostart, Windows firewall rule, single instance, opening URLs. |
| `src/gui/theme.rs` | Create. Palette (light/dark), fonts (Korean fallback), text styles, spacing. |
| `src/gui/widgets.rs` | Create. Toggle switch, primary/secondary/danger buttons, 6-box code input, device row, layout canvas (`snap_edge`). |
| `src/gui/onboarding.rs` | Create. The 4 guide steps plus the show-code screen. |
| `src/gui/settings.rs` | Create. Settings window: 배치 (layout), 키보드·마우스 (keyboard and mouse), 일반 (general), 문제 해결 (troubleshooting). |
| `src/gui/tray.rs` | Create. Builds `TrayView` from the `Model` and maps it to the tray-icon menu, icons and tooltip. |
| `examples/make_icons.rs` | Create. Draws all icons with tiny-skia into `assets/icons/`. |
| `assets/icons/*` | Create (generated, committed). The app PNG, `app.ico`, and the tray `.rgba` files. |
| `build.rs`, `assets/windows/app.rc` | Create. Embeds the exe icon for Windows targets only. |
| `scripts/bundle-macos.sh` | Modify. Add `LSUIElement` and the `.icns` built from the app PNG. |
| `README.md` | Modify. Rewrite install and usage for the guide and the menu-bar menu. |

---

### Task 1: Engine IPC for the GUI

Engine-side changes the GUI needs. Everything stays testable through the existing `conn` test harness (`Node`, `cmd`, `wait`).

**Files:**
- Modify: `src/ipc.rs`, `src/config.rs`, `src/conn.rs`, `src/discovery.rs`, `src/clipboard.rs`, `src/peer.rs`, `src/platform/mod.rs`, `src/platform/macos.rs`, `src/platform/windows.rs`, `src/main.rs`

**Interfaces:**
- Produces, in `ipc.rs`:
  - `Event::Ready { device_id: String, device_name: String, peer: Option<PeerSummary> }` is emitted once by `conn::run` before any other event.
  - `Event::PairCode { code: String, peer_name: String }`.
  - `Command::CancelPair` ends the dialer's pairing in progress. The dialer then emits `PairResult{ok:false, error:"cancelled"}`; with no pairing in progress it does nothing.
  - `Command::UpdatePrefs { prefs: Prefs }`.
  - `Command::ReloadSettings` is removed.
- Produces, in `config.rs`:
  - `#[serde(rename_all="lowercase")] pub enum Language { System, Ko, En }` (default `System`).
  - `Settings.language: Language`.
  - `#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)] pub struct Prefs { device_name, clipboard, invert_scroll_x, invert_scroll_y, edge_inset, keymap, language }`, with `Prefs::of(&Settings) -> Prefs` and `Prefs::apply(&self, &mut Settings)`. `apply` never touches `peer` and clamps `edge_inset` to `2..=200`.
- Produces, in `platform`:
  - `#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)] pub struct PermissionStatus { pub accessibility: bool, pub input_monitoring: bool }`.
  - `pub enum Perm { Accessibility, InputMonitoring }`.
  - `pub fn permission_status() -> PermissionStatus`: Windows returns both true. macOS uses `AXIsProcessTrusted()` and `CGPreflightListenEventAccess()`.
  - `pub fn request_permission(p: Perm)`: macOS uses `AXIsProcessTrustedWithOptions` with `kAXTrustedCheckOptionPrompt = true` and `CGRequestListenEventAccess()`. No-op on Windows.
  - `pub fn open_permission_settings(p: Perm)`: macOS runs `open "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"` or `…?Privacy_ListenEvent`. No-op on Windows.
- Produces, in `EngineLink`: `fn set_clipboard(&self, _on: bool) {}`. `PeerLink` forwards it to `ClipSync::set_enabled(on)`.
- Produces, in `discovery`: `pub fn rename(&self, me: &Identity, name: &str, port: u16) -> Result<()>`. It re-registers the same fullname with the new `name` TXT value.

- [ ] **Step 1: Write the failing tests**

In `src/ipc.rs` `tests`:
```rust
#[test]
fn new_messages_roundtrip() {
    let ready = Event::Ready { device_id: "0123456789abcdef".into(), device_name: "맥".into(), peer: None };
    assert_eq!(serde_json::from_str::<Event>(&serde_json::to_string(&ready).unwrap()).unwrap(), ready);
    let s = serde_json::to_string(&Event::PairCode { code: "012345".into(), peer_name: "PC".into() }).unwrap();
    assert_eq!(s, r#"{"type":"PairCode","code":"012345","peer_name":"PC"}"#);
    for c in [Command::CancelPair, Command::UpdatePrefs { prefs: Prefs::of(&Settings::default()) }] {
        assert_eq!(serde_json::from_str::<Command>(&serde_json::to_string(&c).unwrap()).unwrap(), c);
    }
    assert!(serde_json::from_str::<Command>(r#"{"type":"ReloadSettings"}"#).is_err());
}
```
In `src/config.rs` `tests`:
- `prefs_apply_keeps_peer`: a `Settings` with a peer; `Prefs { device_name: "새 이름", clipboard: false, edge_inset: 999, language: Language::En, .. }.apply(&mut s)`. Asserts:
  - the peer is unchanged;
  - `device_name == "새 이름"`;
  - `edge_inset == 200`;
  - `language == Language::En`.
- `language_serializes_lowercase`: the saved TOML contains `language = "ko"`. A file without `language` loads as `Language::System`.
- `atomic_tmp_names_unique`: two `write_atomic` calls on the same path from two threads, 50 iterations each. Both must succeed, and the final file must parse. The shared `.tmp` name made this race.

In `src/conn.rs` `tests` (use the existing `Node` helpers):
- `ready_is_first_event`: the first event of a fresh node is `Event::Ready` with `peer: None` and the node's `device_id`. Fix the existing assertion at about line 1139 that expected `Status` first: `Status` is now the second event.
- `ready_carries_stored_peer`: after pairing two nodes, restart one node on the same config dir. Its `Ready.peer` is `Some` with the other node's id and edge.
- `update_prefs_persists_and_keeps_peer`: pair, then `a.cmd(Command::UpdatePrefs{prefs})` with `device_name = "Renamed"` and `clipboard = false`. Wait about 300 ms. `Settings::load(a.config)` shows the new name and clipboard, and `peer` is still `Some` with the same id.
- `update_prefs_without_peer`: on an unpaired node, the saved file has the new prefs and `peer == None`.
- `cancel_pair_reports_cancelled`: `b` is in pairing mode. `a.cmd(Pair{addr: b})`. Wait for `PairNeedsCode`, then `a.cmd(CancelPair)`. `a` emits `PairResult{ok:false, error:Some("cancelled")}` within 5 s.
- `pair_code_names_requester`: the `PairCode` that `b` emits has `peer_name ==` `a`'s `device_name`.

- [ ] **Step 2: Run them and see them fail**

Run: `~/.cargo/bin/cargo test --lib -- ipc:: config:: conn::tests::ready conn::tests::update_prefs conn::tests::cancel_pair conn::tests::pair_code_names 2>&1 | tail -30`
Expected: compile errors: `Ready`, `Prefs`, `CancelPair` and `UpdatePrefs` are not defined.

- [ ] **Step 3: Implement**

- `config.rs`:
  - `Language`, `Prefs`, and `Settings.language` with `#[serde(default)]`.
  - `write_atomic` temp name `"{file}.{pid}.{n}.tmp"`, where `n` comes from a process-wide `AtomicU64`.
- `ipc.rs`: the new variants. Remove `ReloadSettings`. Update the `PairResult` doc comment: "too_many_attempts" is the third wrong code of one request.
- `conn.rs`:
  - `run` emits `Ready` first, from the loaded settings.
  - `CancelPair` sets `*self.codes.lock() = None`. The dialer's `recv_timeout` then sees `Disconnected`, which is already `"cancelled"`.
  - `UpdatePrefs`: under the settings lock, `prefs.apply(&mut s)`, remembering whether `device_name` or `clipboard` changed. Then `self.save()`. If the name changed, call `Discovery::rename`: keep the `Discovery` handle in `Core` as `Mutex<Option<Discovery>>` instead of a local in `run`. If clipboard changed, call `self.engine.set_clipboard(on)`.
  - The responder's `PairCode` includes the `Hello`'s (clamped) name.
- `clipboard.rs`: `ClipSync` always spawns its worker and holds an `Arc<AtomicBool>` enabled flag. `set_enabled(bool)`; every public call returns early while disabled. `ClipSync::new(enabled)` keeps its signature.
- `platform`: the three functions above. macOS FFI:
  - `CGPreflightListenEventAccess() -> bool` and `CGRequestListenEventAccess() -> bool` from CoreGraphics;
  - `AXIsProcessTrustedWithOptions(CFDictionaryRef) -> bool` from ApplicationServices, with a dictionary `{kAXTrustedCheckOptionPrompt: kCFBooleanTrue}` built via `core-foundation`.
- `main.rs`: if `args == ["--check-permissions"]`, print `serde_json::to_string(&platform::permission_status())` plus a newline and exit 0. Do this before `Cli::parse` and before the GUI check.

- [ ] **Step 4: Run all tests**

Run: `~/.cargo/bin/cargo test 2>&1 | tail -5`, then `CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc ~/.cargo/bin/cargo check --target x86_64-pc-windows-gnu 2>&1 | tail -3`
Expected: all tests pass (85 from before, plus the new ones); the Windows check is clean. `gui.rs` still compiles: its only engine-facing use is parsing `Event`s.

- [ ] **Step 5: Commit**

```bash
git add src/
git commit -m "feat: engine IPC for the GUI (Ready, CancelPair, UpdatePrefs, permission status)"
```

---

### Task 2: GUI model, engine client and text

The tested core of the GUI. Nothing draws yet, and the old `gui.rs` UI keeps working. Move `src/gui.rs` to `src/gui/mod.rs` unchanged, then add the modules beside it. Mark them `#[allow(dead_code)]` at module level until Task 5 uses them.

**Files:**
- Create: `src/gui/model.rs`, `src/gui/engine.rs`, `src/gui/i18n.rs`
- Move: `src/gui.rs` → `src/gui/mod.rs` (`git mv`; add the `mod` lines)
- Modify: `Cargo.toml` (add `sys-locale = "0.3"`)

**Interfaces:**
- Consumes: `ipc::{Event, Command, State, PeerSummary}` and `config::{Prefs, Language, Settings}` from Task 1.
- Produces, in `i18n.rs`:
  - `#[derive(Clone, Copy, PartialEq, Eq, Debug)] pub enum Lang { Ko, En }`.
  - `pub fn lang_from_locale(locale: Option<&str>) -> Lang`: `Ko` if it starts with `"ko"`, else `En`.
  - `pub fn resolve(pref: Language, system: Option<&str>) -> Lang`.
  - `pub enum T { … }` with `pub fn s(self, lang: Lang) -> &'static str` and `pub const ALL: &[T]`. Generate all three from one `tr! { Key => ("ko", "en"), … }` macro, so a key without both texts cannot compile.
  - `pub fn fill(s: &str, name: &str) -> String` replaces `{name}`.
  - `pub fn pair_error(code: &str) -> T` maps an engine error string to a text key. Unknown strings map to `T::ErrFailed`.
- Produces, in `model.rs`:
  ```rust
  pub enum Screen { Hidden, Onboarding(Step), Settings(Tab) }
  pub enum Step { Permissions, FindDevice, EnterCode, ShowCode, Layout }
  pub enum Tab { Layout, Keyboard, General, Troubleshoot }
  pub enum Pairing { Idle, Dialing { name: String }, NeedsCode { name: String, error: Option<T>, submitted: bool },
                     ShowingCode { code: String, name: String }, Failed { error: T, name: String } }
  pub struct Found { pub id: String, pub name: String, pub os: Os, pub addr: String }
  pub enum Confirm { Replace { new_id: Option<String>, new_addr: Option<String> }, Unpair }
  pub enum Action {
      PermissionsOk,
      PickDevice(String),
      ManualAddr(String),
      CodeChanged(String),
      CancelPairing,
      RetryPairingMode,
      SetEdge(Edge),
      FinishOnboarding,
      OpenSettings(Tab),
      NewDevice,
      Repair,
      AskUnpair,
      ConfirmYes,
      ConfirmNo,
      CloseWindow,
      SetSharing(bool),
      SetPrefs(Prefs),
      EngineStarted,
      EngineExited { permissions_ok: bool },
  }
  pub struct Model { pub screen, pub state: Option<State>, pub me: Option<(String /*id*/, String /*name*/)>,
                     pub peer: Option<PeerSummary>, pub found: Vec<Found>, pub pairing: Pairing,
                     pub confirm: Option<Confirm>, pub sharing: bool, pub prefs: Prefs, pub engine_running: bool,
                     pub error: Option<String>, pub log: VecDeque<String>, /* private timers */ }
  impl Model {
      pub fn new(prefs: Prefs, peer: Option<PeerSummary>, permissions_ok: bool) -> Model;
      pub fn apply(&mut self, ev: Event, now: Instant);
      pub fn act(&mut self, a: Action, now: Instant) -> Vec<Command>;
      pub fn hint(&self, now: Instant) -> Option<T>;   // NoDevicesYet, SlowConnecting
      pub fn needs_repair(&self) -> bool;              // TrustBroken seen or Status{NeedsRepair}; cleared by Paired/Unpaired
      pub fn push_log(&mut self, line: String);        // ring of 500
  }
  pub fn code_input_filter(s: &str) -> String;          // ASCII digits only, at most 6
  pub fn parse_manual_addr(s: &str) -> Option<String>;  // "ip" | "ip:port" | "[v6]:port" -> "ip:port" (port 24800 default)
  pub fn short_id(id: &str) -> String;                  // first 6 chars, e.g. "a1b2c3"
  ```
- Produces, in `engine.rs`:
  - `pub enum Incoming { Event(Event), Line(String) }`.
  - `pub fn parse_line(line: &str) -> Incoming`: JSON that parses as an `Event` becomes `Event`; anything else becomes `Line`.
  - `pub struct EngineProcess` with:
    - `spawn(config: &Path, tx: Sender<Incoming>, wake: impl Fn() + Send + Sync + 'static) -> Result<EngineProcess>`;
    - `send(&mut self, c: &Command) -> io::Result<()>`;
    - `exited(&mut self) -> Option<ExitStatus>`;
    - `stop(self)`: close stdin, wait 1.5 s, then kill.
  - `pub struct RestartPolicy`, with `fn on_exit(&mut self, now: Instant) -> bool`. It returns true for at most 3 exits within 60 s.

Behavior the model must have, as stated by the tests below:
- Showing `Onboarding(FindDevice)` emits `PairingMode{on:true}`. Leaving it for any screen other than `EnterCode`/`ShowCode` emits `PairingMode{on:false}`. Pairing mode stays on during `EnterCode`/`ShowCode`, which belong to the same "new device" session.
- `Model::new`:
  - permissions missing → `Onboarding(Permissions)`;
  - no peer → `Onboarding(FindDevice)`;
  - otherwise → `Hidden`.
  `new` itself returns no commands. The shell calls `act(EngineStarted)` once the child runs, and that call returns the `PairingMode{on:true}` if the screen is FindDevice.
- `PickDevice` with a stored peer whose id differs sets `confirm = Replace` and sends nothing. `ConfirmYes` then sends `Pair`. `NewDevice` with a stored peer asks the same confirmation before opening FindDevice.
- `PairResult{ok:true}` changes nothing: `Paired` follows it. `PairResult{ok:false}` with any error other than `wrong_code` → `Pairing::Failed{error: pair_error(e), name}` and screen `Onboarding(FindDevice)`. A `Failed` from `rejected` or `unreachable` names the device that was picked.
- `Paired` → `peer` set, `Pairing::Idle`, screen `Onboarding(Layout)`. `PairingMode{on:false}` is emitted because we left FindDevice.
- `Status{NeedsRepair}` and `TrustBroken` both mark repair. `Repair` → `Onboarding(FindDevice)`, plus `PairingMode{on:true}`.
- `Unpaired` → `peer = None`. The screen stays, except that `Onboarding(Layout)` returns to `FindDevice`.
- `LayoutChanged{edge}` → `peer.edge = edge`.
- `SetEdge(e)` → `SetEdge{edge:e}` and a local `peer.edge = e`.
- `Found` dedupes by id, updates name and addr, and keeps the list sorted by name, then id. `Lost` removes the entry.
- `SetPrefs(p)` stores `p`. With `engine_running` it returns `[UpdatePrefs{prefs:p}]`. Without, it returns `[]`, and the shell writes the file (see Task 5).
- `EngineExited`:
  - `state = None`, `found` cleared, `Pairing::Idle`, `engine_running = false`, `me` kept;
  - if `!permissions_ok`, screen `Onboarding(Permissions)`.
- `hint`:
  - `NoDevicesYet` once FindDevice has been shown for 10 s with `found` empty;
  - `SlowConnecting` once `state == Connecting` has lasted 30 s. This is the M5 hint.

- [ ] **Step 1: Write the failing tests**

`i18n.rs`:
- `every_key_has_both_texts`: for `t in T::ALL`, `!t.s(Ko).is_empty() && !t.s(En).is_empty()`. Also, `t.s(Ko).contains("{name}") == t.s(En).contains("{name}")`.
- `locale_mapping`: covers these cases.
  - `lang_from_locale(Some("ko-KR")) == Ko`
  - `lang_from_locale(Some("ko")) == Ko`
  - `lang_from_locale(Some("en-US")) == En`
  - `lang_from_locale(None) == En`
  - `resolve(Language::En, Some("ko-KR")) == En`
- `pair_errors_mapped`: each of `"wrong_code"`, `"too_many_attempts"`, `"rejected"`, `"unreachable"`, `"timeout"`, `"cancelled"`, `"version"` and `"failed"` maps to its own `T`, and `"zzz"` maps to `T::ErrFailed`.

`model.rs` (use a fixed `let t0 = Instant::now()` and `t0 + Duration::from_secs(n)`):
- `startup_screens`: `Model::new(p, None, false).screen == Onboarding(Permissions)`; `new(p, None, true)` → `Onboarding(FindDevice)`; `new(p, Some(peer), true)` → `Hidden`.
- `find_screen_toggles_pairing_mode`: `new(p, None, true)` then `act(EngineStarted)` returns `[PairingMode{on:true}]`. `act(CloseWindow)` returns `[PairingMode{on:false}]`, and the screen becomes `Hidden`.
- `dialer_flow`:
  - `apply(Found{id:"aaaa…", name:"회사 PC", …})`;
  - `act(PickDevice("aaaa…")) == [Pair{id:Some(..), addr:None}]`, with pairing `Dialing{name:"회사 PC"}`;
  - `apply(PairNeedsCode{peer_name:"회사 PC"})` → screen `Onboarding(EnterCode)`;
  - `act(CodeChanged("481 9"))` returns `[]`;
  - `act(CodeChanged("481 920"))` returns `[EnterCode{code:"481920"}]`;
  - `apply(PairResult{ok:false, error:Some("wrong_code")})` → `NeedsCode{error:Some(T::ErrWrongCode), submitted:false}`;
  - `apply(Paired{peer})` → screen `Onboarding(Layout)`, and `peer` is set.
- `submit_once`: two `CodeChanged("481920")` calls in a row return `EnterCode` only the first time, because `submitted` is true until a `PairResult` arrives.
- `responder_flow`: on FindDevice, `apply(PairCode{code:"012345", peer_name:"맥북"})` → screen `Onboarding(ShowCode)`, with pairing `ShowingCode`. Then `apply(Paired{..})` → `Onboarding(Layout)`.
- `too_many_attempts_back_to_list`:
  - `PairResult{error:"too_many_attempts"}` while `NeedsCode` → `Pairing::Failed{error:T::ErrTooMany}`, screen `Onboarding(FindDevice)`;
  - `PairingModeOff{reason:"too_many_attempts"}` → `Pairing::Failed{error:T::ErrTooMany}`;
  - `act(RetryPairingMode) == [PairingMode{on:true}]`.
- `close_during_pairing_cancels`: in `NeedsCode`, `act(CloseWindow) == [CancelPair, PairingMode{on:false}]`. In `ShowingCode`, `act(CloseWindow) == [PairingMode{on:false}]`.
- `replace_requires_confirm`: with a stored peer `"bbbb…"`, `act(PickDevice("aaaa…")) == []` and `confirm == Some(Replace{..})`. `act(ConfirmYes) == [Pair{id:Some("aaaa…"), addr:None}]`. `ConfirmNo` clears `confirm` and sends nothing.
- `repair_flow`: `apply(TrustBroken{peer_id})` → `needs_repair() == true`. `act(Repair)` → screen `Onboarding(FindDevice)` and returns `[PairingMode{on:true}]`.
- `layout_events`: `apply(LayoutChanged{edge:Top})` → `peer.edge == Top`. `act(SetEdge(Left)) == [SetEdge{edge:Left}]`, and `peer.edge == Left`.
- `unpaired_from_layout_returns_to_find`: on `Onboarding(Layout)`, `apply(Unpaired)` → `peer == None`, screen `Onboarding(FindDevice)`.
- `found_list_dedup_sorted`: Found B, Found A, Found B with a new addr → 2 entries, sorted [A, B], with B's addr updated. `Lost{A}` → only [B].
- `prefs_route_by_engine_state`: with the engine running, `act(SetPrefs(p2)) == [UpdatePrefs{prefs:p2}]`. After `act(EngineExited{permissions_ok:true})`, `act(SetPrefs(p3)) == []` and `model.prefs == p3`.
- `engine_exit_resets_state`: with state `Connected`, `found` non-empty and pairing `NeedsCode`, `act(EngineExited{permissions_ok:false})` → `state == None`, `found` empty, `Pairing::Idle`, screen `Onboarding(Permissions)`.
- `hints`: on FindDevice with no `Found`, `hint(t0+9s) == None` and `hint(t0+10s) == Some(NoDevicesYet)`. With a peer and `Status{Connecting}` at t0, `hint(t0+30s) == Some(SlowConnecting)`. `Status{Connected}` clears it.
- `code_input_filter`:
  - `"48 19-20" → "481920"`
  - `"４８１"` (full-width) → `""`
  - `"12345678" → "123456"`
  - `"a1b2" → "12"`
- `manual_addr`:
  - `"192.168.0.5" → Some("192.168.0.5:24800")`
  - `"192.168.0.5:25000" → Some("192.168.0.5:25000")`
  - `"[fe80::1]:24800" → Some("[fe80::1]:24800")`
  - `"pc.local" → None`
  - `"" → None`
- `log_ring`: 600 `push_log` calls keep the last 500.

`engine.rs`:
- `parse_line_variants`: `{"type":"Unpaired"}` → `Incoming::Event(Unpaired)`. `"INFO conn: hello"` → `Line`. `{"type":"Nope"}` → `Line`.
- `restart_policy`: exits at t0, t0+10 s and t0+20 s return true. An exit at t0+30 s returns false. A later exit at t0+90 s returns true (the window slid).

- [ ] **Step 2: Run them and see them fail**

Run: `~/.cargo/bin/cargo test --lib gui:: 2>&1 | tail -20`
Expected: compile errors: the modules and items do not exist yet.

- [ ] **Step 3: Implement** the three modules to the interfaces above.

`i18n.rs` holds every user-visible string in this plan, keyed in `T`. The Korean copy for these keys is fixed:

| Key | ko |
|---|---|
| `StepOf` | `{name} / 4` (the shell fills "n") |
| `PermTitle` | `입력 권한 켜기` |
| `PermAccessibility` / `PermInput` / `PermNetwork` | `손쉬운 사용` / `입력 모니터링` / `로컬 네트워크` |
| `PermOpen` | `설정 열기` |
| `PermAuto` | `켜는 즉시 자동으로 확인돼요` |
| `PermNetworkNote` | `다음 단계에서 묻는 창이 뜨면 허용을 눌러 주세요` |
| `PermWindowsTitle` | `방화벽 허용 안내` |
| `PermWindowsBody` | `곧 Windows가 "액세스 허용" 창을 띄우면 개인 네트워크에 체크하고 허용을 눌러 주세요.` |
| `FindTitle` | `연결할 컴퓨터` |
| `FindSub` | `상대 컴퓨터에서도 Local KVM을 켜고 이 화면을 열어 두세요` |
| `ThisDevice` | `이 컴퓨터: {name}` |
| `ManualAddr` | `주소 직접 입력` |
| `ManualAddrHint` | `IP 주소 (예: 192.168.0.12)` |
| `ManualAddrBad` | `IP 주소 형식이 아니에요` |
| `NoDevicesYet` | `아직 찾은 컴퓨터가 없어요. 같은 Wi-Fi(네트워크)인지, 상대 앱이 켜져 있는지 확인하세요.` |
| `CodeTitle` | `{name}에 뜬 코드 입력` |
| `CodeSub` | `이 코드로 두 컴퓨터 사이 통신이 암호화됩니다` |
| `ShowCodeTitle` | `{name}에서 이 코드를 입력하세요` |
| `LayoutTitle` | `{name}는 어디에 있나요?` |
| `LayoutSub` | `끌어서 놓으면 {name}에도 자동으로 맞춰져요` |
| `Done` / `Next` / `Back` / `Cancel` | `완료` / `다음` / `뒤로` / `취소` |
| `DoneHint` | `이제 마우스를 그쪽 화면 끝으로 밀어 보세요. 메뉴 막대 아이콘에서 언제든 설정을 열 수 있어요.` |
| `ErrWrongCode` | `코드가 맞지 않아요. 다시 입력하세요.` |
| `ErrTooMany` | `코드를 여러 번 틀려서 요청이 끝났어요. 다시 시도하세요.` |
| `ErrRejected` | `{name}에서 '새 기기 연결'이 열려 있지 않아요. 상대 컴퓨터에서 Local KVM을 열고 '새 기기 연결'을 눌러 주세요.` |
| `ErrUnreachable` | `{name}에 연결할 수 없어요. 같은 네트워크인지, 앱이 켜져 있는지 확인하세요.` |
| `ErrTimeout` | `시간이 지나 요청이 끝났어요. 다시 시도하세요.` |
| `ErrCancelled` | `연결 요청이 취소됐어요.` |
| `ErrVersion` | `두 컴퓨터의 Local KVM 버전이 달라요. 둘 다 최신 버전으로 업데이트하세요.` |
| `ErrFailed` | `연결하지 못했어요. 다시 시도하세요.` |
| `Retry` | `다시 시도` |
| `ConfirmReplace` | `기존 {name} 연결을 해제하고 바꿀까요?` |
| `ConfirmUnpair` | `{name}와의 연결을 해제할까요? 다시 쓰려면 연결 코드를 다시 입력해야 해요.` |
| `StSearching` / `StConnecting` / `StConnected` / `StForwarding` / `StControlled` / `StPaused` / `StNeedsRepair` / `StStopped` | `연결된 기기 없음` / `연결 중…` / `연결됨 · 암호화` / `{name} 조작 중` / `{name}이(가) 조작 중` / `일시 정지됨` / `다시 연결 필요` / `엔진 멈춤` |
| `SlowConnecting` | `연결이 오래 걸리면 상대 컴퓨터가 켜져 있는지 확인하세요. 상대 앱을 다시 설치했다면 [다시 연결]을 누르세요.` |
| `Repair` | `다시 연결…` |
| `MenuSharing` / `MenuClipboard` / `MenuSettings` / `MenuQuit` | `공유 켜기` / `클립보드 공유` / `설정…` / `종료` |
| `TabLayout` / `TabKeyboard` / `TabGeneral` / `TabTrouble` | `배치` / `키보드·마우스` / `일반` / `문제 해결` |
| `Unpair` / `NewDevice` / `OtherDevice` | `연결 해제` / `새 기기 연결` / `다른 기기 연결` |
| `DeviceName` / `LaunchAtLogin` / `Language` / `LangSystem` | `이 컴퓨터 이름` / `로그인 시 자동 실행` / `언어` / `시스템 설정 따름` |
| `InvertScroll` / `EdgeInset` / `ModKeys` / `ModKeysSub` / `HangulKey` / `ResetDefaults` | `스크롤 방향 반대로` / `가장자리 여백(px)` / `수식 키 (Windows ↔ Mac)` / `두 컴퓨터의 OS가 다를 때만 쓰여요` / `한/영 키` / `기본값으로` |
| `LogCopy` / `RestartEngine` / `FirewallFix` / `FirewallDone` / `OpenPermissions` / `DeviceId` | `로그 복사` / `엔진 다시 시작` / `방화벽 자동 설정` / `방화벽 규칙을 추가했어요` / `권한 설정 열기` / `기기 ID` |
| `EngineFailed` | `엔진이 계속 멈춰요. 아래 로그를 확인하세요.` |

English: write natural equivalents of the same length. For example, `StConnected` = `Connected · encrypted`, `ErrRejected` = `"New device" isn't open on {name}. Open Local KVM there and click "Connect a new device".`

- [ ] **Step 4: Run the tests**

Run: `~/.cargo/bin/cargo test 2>&1 | tail -5`
Expected: all pass, and the old UI still builds.

- [ ] **Step 5: Commit**

```bash
git add Cargo.toml Cargo.lock src/gui/ src/main.rs
git commit -m "feat: GUI model, engine client and Korean/English text"
```

---

### Task 3: OS helpers (permissions, autostart, firewall, single instance)

**Files:**
- Create: `src/gui/sys.rs`
- Modify: `Cargo.toml` (`windows` features: add `"Win32_UI_Shell"`)

**Interfaces:**
- Consumes: `platform::{PermissionStatus, Perm, request_permission, open_permission_settings}` and the `--check-permissions` flag from Task 1.
- Produces:
  ```rust
  pub fn probe_permissions() -> PermissionStatus;      // runs `<exe> --check-permissions` (fresh process: macOS
                                                       // only reports Input Monitoring grants to new processes);
                                                       // any failure -> both false on macOS, both true on Windows
  pub fn launch_agent_plist(exe: &Path) -> String;     // macOS LaunchAgent, Label kr.bainble.lkvm, RunAtLoad true,
                                                       // ProgramArguments [exe]; XML-escapes the path
  pub fn autostart_enabled() -> bool;
  pub fn set_autostart(on: bool) -> Result<()>;        // macOS: write/remove ~/Library/LaunchAgents/kr.bainble.lkvm.plist
                                                       // Windows: reg add/delete HKCU\Software\Microsoft\Windows\CurrentVersion\Run /v LocalKVM
  pub fn reg_run_args(exe: &Path, on: bool) -> Vec<String>;   // arguments for reg.exe (testable)
  pub fn firewall_cmdline(exe: &Path) -> String;       // for cmd.exe /c: delete rule "Local KVM" then add an inbound allow
                                                       // rule for this program, profile=private
  pub fn fix_firewall() -> Result<()>;                 // Windows: ShellExecuteW("runas", "cmd.exe", "/c " + cmdline) (UAC)
  pub enum Instance { Primary(Receiver<()>), Secondary }
  pub fn single_instance(port: u16) -> Instance;       // binds 127.0.0.1:port; on success, a thread accepts connections and
                                                       // sends () per "show\n" line; on AddrInUse, connects, writes "show\n", returns Secondary
  pub const INSTANCE_PORT: u16 = 24801;
  pub fn copy_to_clipboard(text: &str);                // arboard; used by "로그 복사" (copy log)
  ```
  Every child process spawned on Windows uses `CREATE_NO_WINDOW` (`0x0800_0000`).

- [ ] **Step 1: Write the failing tests**

- `plist_escapes_and_runs_at_load`: `launch_agent_plist(Path::new("/Applications/Local KVM & Co.app/Contents/MacOS/local-kvm"))` contains:
  - `<string>kr.bainble.lkvm</string>`;
  - `<key>RunAtLoad</key><true/>`;
  - `Local KVM &amp; Co.app`.
- `reg_args`:
  - `reg_run_args(Path::new(r"C:\Apps\local-kvm.exe"), true) == ["add", r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run", "/v", "LocalKVM", "/t", "REG_SZ", "/d", r#""C:\Apps\local-kvm.exe""#, "/f"]`.
  - With `false`: `["delete", <same key>, "/v", "LocalKVM", "/f"]`.
- `firewall_cmdline_shape`: `firewall_cmdline(Path::new(r"C:\My Apps\local-kvm.exe"))` equals exactly:
  `netsh advfirewall firewall delete rule name="Local KVM" & netsh advfirewall firewall add rule name="Local KVM" dir=in action=allow program="C:\My Apps\local-kvm.exe" enable=yes profile=private`
- `second_instance_signals_first`: pick a free port by binding `127.0.0.1:0`, reading the port and dropping the listener. Then:
  - `single_instance(port)` is `Primary(rx)`;
  - a second `single_instance(port)` is `Secondary`;
  - `rx.recv_timeout(2 s)` is `Ok(())`.

- [ ] **Step 2: Run them and see them fail**

Run: `~/.cargo/bin/cargo test --lib gui::sys 2>&1 | tail -10`
Expected: compile errors: `sys` is not defined.

- [ ] **Step 3: Implement** `sys.rs` to the interfaces above. The platform-specific bodies sit behind `cfg`. The pure builders are compiled on every target, so the tests run on macOS.

- [ ] **Step 4: Run the tests and the Windows check**

Run: `~/.cargo/bin/cargo test 2>&1 | tail -5`, then the Windows `cargo check` command from Task 1.
Expected: all pass; the check is clean.

- [ ] **Step 5: Commit**

```bash
git add Cargo.toml Cargo.lock src/gui/sys.rs src/gui/mod.rs
git commit -m "feat: OS helpers for permissions, autostart, firewall and single instance"
```

---

### Task 4: Theme, widgets and icons

**Files:**
- Create: `src/gui/theme.rs`, `src/gui/widgets.rs`, `examples/make_icons.rs`, `assets/icons/` (generated output, committed)
- Modify: `Cargo.toml` (`[dev-dependencies] tiny-skia = "0.11"`)

**Interfaces:**
- Produces, in `theme.rs`:
  - `pub fn install(ctx: &egui::Context)`. It sets the fonts: the system Korean font as fallback (move `install_korean_font` here). It sets the text styles: Heading 20, Body 14, Button 14, Small 12, Monospace 12. It sets spacing (`item_spacing` 8×8, `button_padding` 12×6) and corner radius 8 on every widget visual. It sets `theme_preference = System`.
  - `pub struct Palette { pub accent, pub ok, pub warn, pub danger, pub muted, pub card }` with `pub fn palette(dark: bool) -> Palette`. `accent` is `#4A8CF0` in both themes; `ok` `#3CB45A`, `warn` `#E9A23B`, `danger` `#E06060`.
- Produces, in `widgets.rs`:
  ```rust
  pub fn toggle(ui: &mut Ui, on: &mut bool) -> Response;                     // iOS-style switch, accent when on
  pub fn primary(ui: &mut Ui, text: &str) -> Response;                       // filled accent button
  pub fn secondary(ui: &mut Ui, text: &str) -> Response;
  pub fn danger(ui: &mut Ui, text: &str) -> Response;                        // red text button
  pub fn code_boxes(ui: &mut Ui, code: &mut String, enabled: bool) -> Response; // 6 boxes over one hidden TextEdit;
                                                                             // applies model::code_input_filter on change;
                                                                             // focus on show; caret box outlined in accent
  pub fn device_row(ui: &mut Ui, name: &str, os: Os, short_id: &str) -> Response; // card row: OS glyph, name, "Windows · ID a1b2c3"
  pub fn layout_canvas(ui: &mut Ui, me: &str, peer: &str, edge: Edge, interactive: bool) -> Option<Edge>;
        // own screen centered (solid accent border), peer screen dashed at `edge`; peer is draggable when
        // interactive; on drag release returns Some(snap_edge(peer_center - me_center)) if it differs from `edge`
  pub fn snap_edge(dx: f32, dy: f32) -> Edge;  // |dx| >= |dy| -> Right if dx > 0 else Left; else Bottom if dy > 0 else Top
  pub fn step_header(ui: &mut Ui, n: u8, label: &str);                       // "2 / 4 · 기기 찾기" muted, small
  ```
- Produces, in `assets/icons/` (written by `cargo run --example make_icons`):
  - `app-1024.png`: the app icon. A rounded square (radius 22%) in a dark slate gradient `#1F2937`→`#111827`. Inside sit two screen outlines side by side, the left one accent-filled. A white cursor arrow crosses the gap between them.
  - `app.ico`: PNG entries at 16, 32, 48 and 256 px. The ICO container is written by hand in the example: a 6-byte header, 16-byte entries, then the PNG data.
  - `tray-mac-{connected,connecting,paused,attention}.rgba` at 44×44 (@2x), black plus alpha. All four show two small screen outlines:
    - connected: both screens filled;
    - connecting: outlines only;
    - paused: a diagonal slash;
    - attention: a small "!" badge at the top right.
  - `tray-win-{connected,connecting,paused,attention}.rgba` at 32×32. Same shapes in accent blue with white fill. Attention uses `#E9A23B`.
  - The `.rgba` files are raw RGBA8 with no header, so the app loads them with `include_bytes!` and needs no image decoder.

- [ ] **Step 1: Write the failing tests** (in `widgets.rs`)

- `snap_edge_cases`:
  - `snap_edge(120.0, 10.0) == Right`
  - `snap_edge(-120.0, 30.0) == Left`
  - `snap_edge(5.0, -90.0) == Top`
  - `snap_edge(-5.0, 90.0) == Bottom`
  - `snap_edge(50.0, 50.0) == Right` (a tie goes horizontal)
  - `snap_edge(0.0, 0.0) == Right`
- `icons_have_expected_size` (in `gui/tray.rs` later; for now in `widgets.rs` tests): each `tray-mac-*.rgba` has `include_bytes!` length `44*44*4`; each `tray-win-*.rgba` has `32*32*4`.

- [ ] **Step 2: Run them and see them fail**

Run: `~/.cargo/bin/cargo test --lib gui::widgets 2>&1 | tail -10`
Expected: compile errors: `widgets` is not defined and the icon files are missing.

- [ ] **Step 3: Write `examples/make_icons.rs`, run it, implement `theme.rs` and `widgets.rs`**

Run: `~/.cargo/bin/cargo run --example make_icons`
Expected: prints the 11 written paths. Then open `assets/icons/app-1024.png` and look at it, to check the drawing reads as "two screens + cursor".

- [ ] **Step 4: Run the tests**

Run: `~/.cargo/bin/cargo test 2>&1 | tail -5`
Expected: all pass.

- [ ] **Step 5: Commit**

```bash
git add Cargo.toml Cargo.lock examples/make_icons.rs assets/icons src/gui/theme.rs src/gui/widgets.rs src/gui/mod.rs
git commit -m "feat: GUI theme, widgets and icons"
```

---

### Task 5: App shell, onboarding guide and tray menu

This task replaces the old placeholder UI. After it, a fresh install walks through the guide and then lives in the menu bar.

**Files:**
- Rewrite: `src/gui/mod.rs`
- Create: `src/gui/onboarding.rs`, `src/gui/tray.rs`

**Interfaces:**
- Consumes: `Model`, `Action`, `Screen`, `Step` (Task 2); `EngineProcess`, `RestartPolicy`, `Incoming` (Task 2); `sys::*` (Task 3); `theme`, `widgets` (Task 4); `i18n::{T, Lang, resolve, fill, pair_error}` (Task 2).
- Produces, in `tray.rs`:
  ```rust
  pub enum TrayIconKind { Connected, Connecting, Paused, Attention }
  pub enum TrayItem { Header(String), Repair, Sharing(bool), Clipboard(bool), Settings, Quit, Separator }
  pub struct TrayView { pub icon: TrayIconKind, pub tooltip: String, pub items: Vec<TrayItem> }  // PartialEq
  pub fn tray_view(m: &Model, lang: Lang) -> TrayView;
  pub struct Tray { … }   // owns TrayIcon; `update(&mut self, v: &TrayView)` rebuilds the menu only when `items` changed,
                          // swaps the icon only when `icon` changed; `events() -> Vec<TrayItem>` (clicked items)
  ```
  `tray_view` rules:
  - Header: `"{peer name} · {status}"`, or `StSearching` with no peer.
  - `Repair` only while repair is needed.
  - `Sharing`/`Clipboard` only with a peer.
  - `Settings` and `Quit` always, with `Separator` before `Quit`.
  - Icon:
    - Attention when repair is needed, the engine is not running, or `Model.error` is set;
    - Paused when `state == Paused`;
    - Connected when `state` is Connected/Forwarding/Controlled;
    - otherwise Connecting.
  - The menu opens on left click on both OSes (`with_menu_on_left_click(true)`). The macOS icon is a template (`with_icon_as_template(true)`).
- Produces, in `onboarding.rs`: `pub fn show(ui: &mut Ui, m: &Model, lang: Lang, perms: PermissionStatus, ui_state: &mut OnboardingUi) -> Vec<Action>`. `OnboardingUi` holds the code being typed, the manual address text and the manual-address error. Screen content follows the mockup (`chosen-direction.html` ①):
  - **Permissions.**
    - macOS: three rows. Each row shows ✓ (ok color) or ○ (warn color), the name, and a [설정 열기] (open settings) link while missing. The link calls `request_permission` then `open_permission_settings`. Local network is a note row (`PermNetworkNote`).
    - Windows: `PermWindowsTitle` and `PermWindowsBody`.
    - [다음] (next) is enabled once both permissions are true.
  - **FindDevice.**
    - The list of `device_row`s; a click sends `PickDevice`.
    - `ThisDevice` with `short_id` at the bottom, so the other screen can match the ID.
    - The `NoDevicesYet` hint.
    - A collapsible "주소 직접 입력" (enter address manually) with a field and [연결] (connect). It shows `ManualAddrBad` when `parse_manual_addr` returns `None`.
    - A `Pairing::Failed` error in a warn-colored line with [다시 시도] (retry), which sends `RetryPairingMode`.
  - **EnterCode.** `CodeTitle`, the `code_boxes`, `CodeSub`, the error line, and [취소] (cancel), which sends `CancelPairing`. A wrong code clears the boxes.
  - **ShowCode.** `ShowCodeTitle`, the 6 digits large (44 px, monospace, letter-spaced "012 345"), `CodeSub`, and [취소].
  - **Layout.** `LayoutTitle`, the interactive `layout_canvas` (a drop sends `SetEdge`), `LayoutSub`, `DoneHint`, and [완료] (done), which sends `FinishOnboarding`.
- In `mod.rs`, the shell:
  - `gui::run`:
    1. `sys::single_instance(INSTANCE_PORT)`. On `Secondary`, return `Ok(())`.
    2. Read `Settings::load` read-only. On error, keep the defaults, set `Model.error` and do not start the engine: there is no way to repair it from the GUI; the error and file path show under troubleshooting.
    3. `probe_permissions()`.
    4. `Model::new`.
    5. Start eframe with `with_visible(screen != Hidden)` and `with_resizable(false)`.
  - The engine starts only when permissions are ok. It is restarted per `RestartPolicy` after an unexpected exit; after the policy refuses, set `Model.error = Some(T::EngineFailed.s(lang).to_string())`. While on `Onboarding(Permissions)`, re-probe every 1.5 s, and on success `act(PermissionsOk)` and start the engine.
  - `logic()`:
    1. Drain the engine channel into `model.apply` / `push_log`.
    2. Drain the instance channel: show the window on `Settings(Layout)`, or the current onboarding step.
    3. Drain tray events into `Action`s.
    4. Poll the engine exit.
    5. Send each returned `Command` with `EngineProcess::send`.
    6. Apply `Screen` changes to the window: `Visible`, `Focus`, and `InnerSize` — onboarding 520×460, settings 680×480.
    7. `request_repaint_after(250 ms)`.
  - Close request (red X): `act(CloseWindow)` and hide. Quit only from the tray `Quit`, which stops the engine and closes.
  - `Action::SetPrefs` with an empty command list (no engine running): `Settings::load` from disk, `prefs.apply`, then `save`.
  - Language: `resolve(model.prefs.language, sys_locale::get_locale().as_deref())`, re-evaluated each frame (cheap).
  - The confirm dialog (`model.confirm`) is a modal `egui::Modal`-style centered window with [취소] and the action button (danger style for Unpair).
  - The Settings screen draws a placeholder ("Task 6") until Task 6.

- [ ] **Step 1: Write the failing tests** (in `tray.rs`)

- `tray_without_peer`: `tray_view(&Model::new(p, None, true), Ko)`. The items are `[Header("연결된 기기 없음"), Settings, Separator, Quit]`, and the icon is `Connecting`.
- `tray_connected`: with a peer named "회사 PC", `apply(Status{Connected})`. The header is `"회사 PC · 연결됨 · 암호화"`, the items contain `Sharing(true)` and `Clipboard(true)`, and the icon is `Connected`.
- `tray_repair`: after `TrustBroken`, the items contain `Repair` and the icon is `Attention`.
- `tray_paused`: after `act(SetSharing(false))` and `apply(Status{Paused})`, the icon is `Paused` and the items contain `Sharing(false)`.
- `tray_engine_down`: after `act(EngineExited{permissions_ok:true})`, the icon is `Attention`.

- [ ] **Step 2: Run them and see them fail**

Run: `~/.cargo/bin/cargo test --lib gui::tray 2>&1 | tail -10`
Expected: compile errors: `tray_view` is not defined.

- [ ] **Step 3: Implement** `tray.rs`, `onboarding.rs` and the `mod.rs` shell. Delete the old placeholder form, `Shared` and `pump`.

- [ ] **Step 4: Run the tests, build, and run it**

Run: `~/.cargo/bin/cargo test 2>&1 | tail -5`, then `~/.cargo/bin/cargo build --release 2>&1 | tail -2`, then the Windows check.
Expected: all pass; the build and check are clean. Then do a manual check on this Mac:
1. Move `~/Library/Application Support/local-kvm/config.toml` aside.
2. Run `target/release/local-kvm`. The guide opens at step 1, or step 2 if permissions are already granted.
3. Start a second `target/release/local-kvm`. It exits, and the first window comes to the front.
4. Close the window. The menu-bar icon remains, and its menu shows "연결된 기기 없음" (no device connected).
5. Restore the config afterwards.

Record what was seen in the task report.

- [ ] **Step 5: Commit**

```bash
git add src/gui/
git commit -m "feat: onboarding guide and menu-bar menu"
```

---

### Task 6: Settings window

**Files:**
- Create: `src/gui/settings.rs`
- Modify: `src/gui/mod.rs` (draw the settings screen instead of the placeholder)

**Interfaces:**
- Consumes: Task 2–5 items; `keymap::{MacMod, LangKey, ModMap}`; `sys::{autostart_enabled, set_autostart, fix_firewall, copy_to_clipboard, probe_permissions}`; `platform::open_permission_settings`.
- Produces: `pub fn show(ui: &mut Ui, m: &Model, lang: Lang, st: &mut SettingsUi) -> Vec<Action>`. `SettingsUi` holds the device-name edit buffer, the cached autostart state and the last firewall result. Layout follows mockup ③: a sidebar 150 px wide with the 4 tabs, the active tab in accent, and content on the right.
  - **배치 (Layout).**
    - With a peer: the interactive `layout_canvas` (drop → `SetEdge`); `"{name} · {OS} · ID {short_id}"`; [다른 기기 연결] (connect another device) → `NewDevice`, which goes through the replace confirmation; and the danger button [연결 해제] (disconnect) → `AskUnpair`, then the confirmation, then `Unpair`.
    - Without a peer: `StSearching` and a primary [새 기기 연결] (connect a new device) → `NewDevice`.
  - **키보드·마우스 (Keyboard and mouse).** The modifier combo boxes and the 한/영 (Korean/English) key, carried over from the old form with the new `T` labels; `ModKeysSub`; [기본값으로] (reset to defaults); the scroll inversion toggles (horizontal/vertical); and `EdgeInset` (a `DragValue` 2..=200). Every change sends `SetPrefs(new_prefs)`.
  - **일반 (General).**
    - `DeviceName`: a text field. It sends `SetPrefs` on Enter or focus loss, with the name trimmed; empty is ignored.
    - `LaunchAtLogin`: a toggle calling `set_autostart`; on failure, show the error inline.
    - `Language`: a combo with `LangSystem` / 한국어 / English → `SetPrefs`.
    - `MenuClipboard`: a toggle → `SetPrefs`.
  - **문제 해결 (Troubleshooting).**
    - A status line, the same text as the tray header.
    - `DeviceId` with the full id (selectable label).
    - `Model.error` in danger color.
    - The log view: monospace, stick to bottom, 500 lines.
    - [로그 복사] (copy log) copies the log joined with `\n`.
    - [엔진 다시 시작] (restart engine) stops and spawns the engine, resetting `RestartPolicy`.
    - Windows only: [방화벽 자동 설정] (set up firewall) → `fix_firewall()`; show `FirewallDone` or the error.
    - macOS only: [권한 설정 열기] (open permission settings) → `open_permission_settings(Accessibility)`.
  - Opening Settings from the tray → `OpenSettings(Tab::Layout)`, or `Tab::Troubleshoot` when `Model.error` is set.

- [ ] **Step 1: Write the failing tests** (in `settings.rs`, pure helpers only)

- `fn rename_prefs(p: &Prefs, typed: &str) -> Option<Prefs>`: `rename_prefs(&p, "  거실 맥북 ")` is `Some` with `device_name == "거실 맥북"`; `rename_prefs(&p, "   ")` is `None`; `rename_prefs(&p, &p.device_name)` is `None` (unchanged).
- `fn tab_for_open(m: &Model) -> Tab`: returns `Troubleshoot` when `m.error` is `Some`, otherwise `Layout`.

- [ ] **Step 2: Run them and see them fail**

Run: `~/.cargo/bin/cargo test --lib gui::settings 2>&1 | tail -10`
Expected: compile errors.

- [ ] **Step 3: Implement** `settings.rs` and wire it into `mod.rs`.

- [ ] **Step 4: Run the tests, build, and run it**

Run: `~/.cargo/bin/cargo test 2>&1 | tail -5`, the release build, and the Windows check.
Expected: all pass. Then do a manual check on this Mac, with a temporary config dir and the engine running:
- rename the device, then check `config.toml` shows the new name;
- toggle clipboard;
- switch the language to English, and every visible label changes;
- [로그 복사] puts the log on the clipboard.

Record what was seen.

- [ ] **Step 5: Commit**

```bash
git add src/gui/
git commit -m "feat: settings window (layout, keyboard, general, troubleshooting)"
```

---

### Task 7: Packaging and docs

**Files:**
- Create: `build.rs`, `assets/windows/app.rc`
- Modify: `Cargo.toml` (`[build-dependencies] embed-resource = "3"`), `src/main.rs`, `scripts/bundle-macos.sh`, `scripts/build-windows.sh`, `README.md`, `config.example.toml`

**Interfaces:**
- Consumes: `assets/icons/app-1024.png` and `assets/icons/app.ico` (Task 4).

- [ ] **Step 1: Windows icon and subsystem**

- `build.rs`: when `CARGO_CFG_TARGET_OS == "windows"`, call `embed_resource::compile("assets/windows/app.rc", embed_resource::NONE)`. `app.rc` contains `1 ICON "../icons/app.ico"`.
- `src/main.rs` gets `#![cfg_attr(windows, windows_subsystem = "windows")]`, and the `FreeConsole` call in `gui::run` is removed. Pipes the GUI gives the engine child still work under the windows subsystem.
- `scripts/build-windows.sh`: export `CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc` plus the windres used by embed-resource (`RC_x86_64_pc_windows_gnu=x86_64-w64-mingw32-windres`). Stop copying `config.example.toml` into `dist/windows/`.

Run: `scripts/build-windows.sh && x86_64-w64-mingw32-objdump -x dist/windows/local-kvm.exe | grep -i -c "resource"`
Expected: the build succeeds, and the count is non-zero (a resource directory is present).

- [ ] **Step 2: macOS bundle**

In `scripts/bundle-macos.sh`:
- add `<key>LSUIElement</key><true/>` and `<key>CFBundleIconFile</key><string>AppIcon</string>` to the Info.plist;
- build `AppIcon.icns` into `Contents/Resources/`. Use `sips -z` on `assets/icons/app-1024.png` for the sizes 16, 32, 64, 128, 256, 512 and 1024 into an `AppIcon.iconset` with Apple's file names (`icon_16x16.png`, `icon_16x16@2x.png`, …), then `iconutil -c icns`.

Run: `scripts/bundle-macos.sh` (ad-hoc, with no `SIGN_IDENTITY`), then `plutil -extract LSUIElement raw dist/LocalKVM.app/Contents/Info.plist && ls dist/LocalKVM.app/Contents/Resources/AppIcon.icns`
Expected: `true`, and the file exists. Open the app: no Dock icon, the menu-bar icon shows, and Finder shows the new app icon.

- [ ] **Step 3: Docs**

Rewrite the 설치 (install) and 실행과 페어링 (running and pairing) sections of `README.md`, in Korean, for the new flow:
- the 4-step guide;
- "새 기기 연결" on both computers;
- the code shown on one screen, entered on the other;
- dragging the layout;
- the menu-bar/tray menu items;
- settings tabs;
- 문제 해결: the firewall button on Windows; the local network permission on macOS (시스템 설정 > 개인정보 보호 및 보안 > 로컬 네트워크, i.e. System Settings > Privacy & Security > Local Network); "연결 중이 오래 걸릴 때" (when connecting takes long).

Remove the Start/Stop wording and the GUI status table rows that no longer exist. Keep the 동작 (behavior) section. Put a `language = "system"` line, with a comment, in `config.example.toml`.

- [ ] **Step 4: Full verification**

Run: `~/.cargo/bin/cargo test 2>&1 | tail -3 && ~/.cargo/bin/cargo build --release 2>&1 | tail -1 && scripts/build-windows.sh | tail -1`
Expected: all tests pass, and both builds succeed.

- [ ] **Step 5: Commit**

```bash
git add build.rs assets/windows Cargo.toml Cargo.lock src/main.rs src/gui/mod.rs scripts README.md config.example.toml
git commit -m "build: app icons, menu-bar app bundle, Windows GUI subsystem, README for the new UI"
```

---

## Not in this plan (left for the release checklist)

- A manual Mac ↔ Windows end-to-end run of the whole guide on two real machines (pairing both directions, layout sync, unpair, repair). Needed before the release; it cannot be done on this one Mac.
- Pre-release items deferred from plan 1:
  - unauthenticated inbound connections blocking auto-dial and spawning uncapped threads;
  - Windows rename on a locked config file;
  - zeroizing keys;
  - a Noise prologue.

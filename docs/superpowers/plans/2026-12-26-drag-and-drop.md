# Drag and Drop Across Screens Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Drag files or folders across the screen edge and drop them into any app on the other computer.

**Architecture:** The sender's user process finds the dragged paths; the engine cancels the local drag with Esc and crosses with `Msg::DragStart`. The receiver makes empty placeholders, starts a real native drag of them from a small window in the user process, and receives the files meanwhile; the engine holds back the button release until the placeholders are filled. All injection stays in the engine; all windows stay in the user process (`share`).

**Tech Stack:** Rust, objc2 / objc2-app-kit 0.3 + dispatch2 0.3 (macOS), windows 0.62 (OLE drag and drop).

**Spec:** `docs/superpowers/specs/2026-12-25-drag-and-drop-design.md`. Working example of every OS call used below: `spikes/dragdrop/src/{mac,win}.rs` (reference only; delete `spikes/` in the last task).

**Where this differs from the spec:**
- The top-level item list travels in `DragStart`, not in `FilesOffer`, so the receiver starts the drag without waiting for the sender's scan.
- For the same reason, a drag that cannot be sent (over a limit, unreadable, busy) starts on the receiver and is cancelled a moment later, instead of never starting.

## Global Constraints

- Protocol `VERSION` 11 → 12. New `Msg` variants go at the end of the enum.
- Copy only (`NSDragOperation::Copy`, `DROPEFFECT_COPY`). The source files are only read.
- All or nothing: one missing file means no drop.
- The injected button is never released while a drag is being abandoned: Esc first, then release.
- Limits unchanged: 5,000 files, 2 GiB, 256 MiB per file.
- Windows detection waits at most 150 ms, and only while the left button is held.
- Stage folder `<temp>/LocalKVM-drag/<batch>/`; removed on cancel; folders older than 7 days removed at app start.
- No new setting. Nothing happens while sharing is paused. Independent of clipboard sharing.
- Windows and drags only in the logged-in user's process; never from the SYSTEM engine. macOS AppKit only on the main thread, Windows OLE only on one STA thread.
- Commits carry no `Co-Authored-By` trailer.
- Every task ends green: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, and `cargo clippy --target x86_64-pc-windows-gnu --all-targets -- -D warnings`.

## Review Focus

1. Button released at once, before the drag window exists or the files arrive: the drop still happens, after the files (Task 5).
2. Two dragged items with the same name from different folders: both arrive, under distinct names (Task 3).
3. Connection lost or sharing paused while the cursor is frozen: cursor freed, button released after Esc, stage removed (Task 5).
4. A zero-byte file or an empty folder: its placeholder already looks complete, but the drop still waits for the batch to finish (Task 4).
5. A source file unreadable or over a limit: the receiver's drag is cancelled, nothing half-dropped (Task 3).

## File Structure

| File | Role |
|---|---|
| `src/protocol.rs` | `DragItem`, `Msg::DragStart`, `Msg::DragCancel`, `FilesOffer.drag` |
| `src/dragstage.rs` (new) | Placeholders, filling them, cleanup |
| `src/dragstate.rs` (new) | Pure state machine of the receiving side; crossing decision of the sending side |
| `src/filexfer.rs`, `src/xscan.rs` | Sending and receiving a drag batch |
| `src/share.rs`, `src/helper.rs` | Drag commands and replies, in-process and over the helper pipe |
| `src/dragui/{mod,macos,windows}.rs` (new) | `DragUi`: probe, drag window, native drag |
| `src/peer.rs`, `src/platform/*.rs` | Injection, freezing, crossing |
| `src/ipc.rs`, `src/gui/model.rs` | `Event::Batch.drag` |

---

### Task 1: Protocol v12

**Files:** Modify `src/protocol.rs`; every `Msg::FilesOffer` construction and pattern (`filexfer.rs`, `share.rs`, `helper.rs`, `peer.rs`).

**Interfaces (produces):**
```rust
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct DragItem { pub name: String, pub dir: bool }
// appended to Msg, in this order
DragStart { items: Vec<DragItem> },   // sender -> receiver, right after EnterScreen
DragCancel,                           // sender -> receiver: the files will not come
// Msg::FilesOffer gains, after `clip`
drag: bool,
```

- [ ] **Step 1: Failing tests** in `protocol.rs`: `drag_messages_round_trip` (encode/decode equality for `DragStart { items: vec![DragItem { name: "사진".into(), dir: true }] }`, `DragCancel`, and a `FilesOffer` with `drag: true`); change the version assertion to `assert_eq!(VERSION, 12)`.
- [ ] **Step 2:** `cargo test protocol` — fails to compile (`DragItem` unknown).
- [ ] **Step 3:** Add the types; set `VERSION = 12`; pass `drag: false` at existing construction sites.
- [ ] **Step 4:** Full check passes. Commit `feat: protocol v12 messages for drag and drop`.

### Task 2: Stage folders

**Files:** Create `src/dragstage.rs`; modify `src/main.rs` (`mod dragstage;`, call `clean_old` at engine start).

**Interfaces (consumes `DragItem`; produces):**
```rust
pub struct Stage { /* dir, items */ }
pub fn base_dir() -> PathBuf;                               // temp_dir().join("LocalKVM-drag")
pub const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);
impl Stage {
    pub fn create(base: &Path, items: &[DragItem]) -> io::Result<Stage>;
    pub fn items(&self) -> Vec<(PathBuf, bool)>;            // placeholder path, is folder
    pub fn incoming(&self) -> PathBuf;                      // where the batch is received
    pub fn fill(&self) -> io::Result<()>;                   // incoming -> placeholders
    pub fn discard(self);
}
pub fn clean_old(base: &Path, now: SystemTime, keep: Duration);
```
Layout: `<base>/<unique>/items/<name>` (dragged) and `<base>/<unique>/incoming/` (received). `create` sanitizes each name with `xfile::sanitize_name`, and fails on an empty list or on two names equal ignoring case. `fill` writes each file's bytes **into** the existing placeholder (`OpenOptions` truncate + `io::copy`, not rename: the OS drag holds that file), and renames a folder's children into the placeholder folder. A missing incoming entry is an error.

- [ ] **Step 1: Failing tests** (use `xfile::test_dir`):

```rust
fn item(name: &str, dir: bool) -> DragItem { DragItem { name: name.into(), dir } }

#[test] fn placeholders_are_empty_then_filled_in_place() {
    let s = Stage::create(&test_dir("stage-fill"), &[item("a.txt", false), item("d", true)]).unwrap();
    let [(file, false), (folder, true)] = &s.items()[..] else { panic!() };
    assert_eq!(std::fs::metadata(file).unwrap().len(), 0);
    assert_eq!(std::fs::read_dir(folder).unwrap().count(), 0);
    std::fs::write(s.incoming().join("a.txt"), "abc").unwrap();
    std::fs::create_dir_all(s.incoming().join("d/sub")).unwrap();
    std::fs::write(s.incoming().join("d/sub/b"), "b").unwrap();
    s.fill().unwrap();
    assert_eq!(std::fs::read_to_string(file).unwrap(), "abc");
    assert_eq!(std::fs::read_to_string(folder.join("sub/b")).unwrap(), "b");
}
#[test] fn a_missing_item_fails_the_fill()          // create [a.txt], write nothing: fill() is Err
#[test] fn colliding_names_are_refused()            // [item("A",false), item("a",false)] and [] are Err
#[test] fn names_cannot_leave_the_stage()           // item("../x",false): the placeholder's parent is <dir>/items
#[test] fn discard_removes_the_batch_folder()
#[test] fn only_old_batches_are_cleaned()           // clean_old(base, now + KEEP + 1s, KEEP) removes; (base, now, KEEP) keeps
```
- [ ] **Step 2:** `cargo test dragstage` fails. **Step 3:** implement. **Step 4:** passes; commit `feat: stage folders for dragged files`.

### Task 3: Sending a drag batch

**Files:** Modify `src/xscan.rs`, `src/filexfer.rs`.

**Interfaces (produces):**
```rust
pub fn xscan::drag_items(paths: &[PathBuf]) -> Result<Vec<DragItem>, ScanError>;  // same names, same order of dedup, as scan_clip
impl FileSync { pub fn send_drag(&self, paths: Vec<PathBuf>, link: Sender<Msg>); }
```
A drag send is `scan_clip` with the normal file limits (not the clipboard limits), offered as `FilesOffer { root: Some("drag"), clip: false, drag: true }`. Every way it ends other than `Done` with nothing failed (busy, scan error, unreadable folder, refusal, timeout, cancel, a skipped file) also sends `Msg::DragCancel` once. `drag_items` never reads file contents.

- [ ] **Step 1: Failing tests** (use the `connected` pair harness):
  - `drag_items_match_the_scan`: `x/a.txt`, `y/a.txt`, folder `x/d` → `[a.txt file, a (1).txt file, d folder]`, and `scan_clip`'s top-level names are the same set.
  - `a_drag_offer_is_marked`: the first message of `send_drag` is `FilesOffer { clip: false, drag: true, .. }`.
  - `a_drag_that_cannot_be_read_is_cancelled`: a missing path → the link receives `Msg::DragCancel` and no offer.
  - `a_refused_drag_is_cancelled`: answer the offer with `FilesReply { accept: false }` → `DragCancel`.
  - `a_busy_sender_cancels_the_drag`: `send_drag` while another send runs → `DragCancel`; the first send goes on.
- [ ] **Step 2:** fails. **Step 3:** implement (add a `drag: bool` next to `clip` in `Cmd::Send`, `scanning`, `SendBatch`). **Step 4:** passes; commit `feat: send a drag batch`.

### Task 4: Receiving a drag batch

**Files:** Modify `src/filexfer.rs`, `src/ipc.rs`, `src/gui/model.rs`, `src/gui/tray.rs`.

**Interfaces (consumes `Stage`; produces):**
```rust
impl FileSync {
    pub fn expect_drag(&self, stage: Stage);          // the next drag offer goes into it
    pub fn drop_drag(&self);                          // cancel the batch (FilesCancel) and discard the stage
    pub fn set_drag_hook(&self, done: Arc<dyn Fn(bool) + Send + Sync>);
}
// Event::Batch gains `drag: bool`
```
A drag offer is received into `stage.incoming()` (no root folder of its own). `done(true)` only after the batch is `Done`, `failed == 0`, `ok == count`, and `stage.fill()` succeeded; every other end, including a refused offer, calls `done(false)` once. A drag offer with no stage expected is refused `invalid`. In the GUI a drag batch never sets `last_received` and makes no "received" notice; its failures notify as ordinary ones.

- [ ] **Step 1: Failing tests:**
  - `a_drag_batch_fills_the_stage_then_reports`: pair harness, one 3-byte file; after `done(true)` the placeholder holds the 3 bytes.
  - `an_empty_file_and_folder_report_only_when_the_batch_is_done`: receiver harness, offer then start/end without `FilesDone` → hook not called; after `FilesDone` → `true`.
  - `a_lost_file_reports_failure`: `FilesDone { sent: 0, failed: 1 }` → `false`.
  - `a_drag_offer_without_a_stage_is_refused`.
  - `gui::model`: `a_drag_batch_is_quiet_when_it_works` (no notice, `last_received` unchanged) and `a_failed_drag_batch_notifies`.
- [ ] **Step 2:** fails. **Step 3:** implement. **Step 4:** passes; commit `feat: receive a drag batch into its stage`.

### Task 5: State machine

**Files:** Create `src/dragstate.rs`; modify `src/main.rs`.

**Interfaces (produces):**
```rust
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Input { Start, SourceReady, Began, Release, FilesReady, Leave, Cancel, Ended { dropped: bool } }
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action { ShowSource, Press, Lift, Escape, Freeze, Thaw, CancelSource, CancelFiles, Discard }
#[derive(Default)] pub struct DragState { /* phase, released, files */ }
impl DragState {
    pub fn step(&mut self, input: Input) -> Vec<Action>;
    pub fn active(&self) -> bool;   // not idle: the left button belongs to the drag
    pub fn frozen(&self) -> bool;   // released, waiting for files
}
/// Sending side: what an edge (or hotkey) crossing does.
pub enum Crossing { Cross, Probe, Wait }
pub fn crossing(left_held: bool, probing: Option<Instant>, now: Instant) -> Crossing;
```
`Cancel` covers: file failure, `DragCancel`, click or Esc while frozen, disconnect, pause, and a 2 s wait for `SourceReady` or `Began`. `Leave` is control leaving this machine.

| Phase | Input | Actions → phase |
|---|---|---|
| Idle | Start | ShowSource → Preparing |
| Preparing | SourceReady | Press → Pressed |
| Pressed | Began | released && files: Lift → Finishing; released only: Freeze → Waiting; else → Dragging |
| Preparing, Pressed | Release / FilesReady | remembered |
| Dragging | Release | files: Lift → Finishing; else Freeze → Waiting |
| Dragging | FilesReady | remembered |
| Waiting | FilesReady | Thaw, Lift → Finishing |
| Waiting | Leave | nothing |
| Preparing, Pressed | Leave | released: nothing; else as Cancel |
| Dragging | Leave | as Cancel |
| Preparing | Cancel | CancelSource, CancelFiles, Discard → Idle |
| Pressed | Cancel | Escape, Lift, CancelSource, CancelFiles, Discard → Idle |
| Dragging | Cancel | Escape, Lift, CancelFiles, Discard → Idle |
| Waiting | Cancel | Thaw, Escape, Lift, CancelFiles, Discard → Idle |
| Dragging | Ended | Lift, CancelFiles, Discard → Idle |
| Waiting | Ended | Thaw, Lift, CancelFiles, Discard → Idle |
| Finishing | Ended | dropped: nothing; else Discard → Idle |
| any | anything else | nothing |

`crossing`: `!left_held` → Cross; probing younger than 400 ms → Wait; older probe → Cross; no probe → Probe.

- [ ] **Step 1: Failing tests**, one per table row, plus:

```rust
use Action::*; use Input::*;
fn run(s: &mut DragState, inputs: &[Input]) -> Vec<Action> { inputs.iter().flat_map(|&i| s.step(i)).collect() }

#[test] fn release_before_anything_is_ready_still_drops_after_the_files() {
    let mut s = DragState::default();
    assert_eq!(run(&mut s, &[Start, Release, SourceReady, Began]), [ShowSource, Press, Freeze]);
    assert!(s.active() && s.frozen());
    assert_eq!(run(&mut s, &[FilesReady]), [Thaw, Lift]);
}
```
Also `lost_while_frozen_frees_the_cursor` (`…Release` then `Cancel` → `[Thaw, Escape, Lift, CancelFiles, Discard]`), `leaving_while_frozen_keeps_the_drop`, `a_second_start_is_ignored`, `crossing_probes_only_with_the_left_button`.
- [ ] **Step 2:** fails. **Step 3:** implement. **Step 4:** passes; commit `feat: drag state machine`.

### Task 6: Sharing commands and `DragUi`

**Files:** Create `src/dragui/mod.rs` (trait, no-op `NoUi`); modify `src/share.rs`, `src/helper.rs`, `src/main.rs`.

**Interfaces (produces):**
```rust
pub enum UiEvent { Ready, Began, Ended { dropped: bool } }
pub trait DragUi: Send + Sync {
    fn arm(&self);                                                          // left button went down here
    fn probe(&self, reply: Box<dyn FnOnce(Option<Vec<PathBuf>>) + Send>);   // answers within 150 ms
    fn show(&self, items: Vec<(PathBuf, bool)>, events: Sender<UiEvent>);   // window at the cursor
    fn cancel(&self);                                                       // remove the window
}
// ShareCmd adds: DragArm, DragProbe, DragSend { paths: Vec<String> }, DragShow { items: Vec<DragItem> }, DragHide, DragDiscard
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum DragOut { Probed(Option<Vec<(String, bool)>>), Ready, Began, Ended { dropped: bool }, Files { ok: bool } }
// ShareOut adds Drag(DragOut); WireOut adds Drag(DragOut)
```
`Probed` carries each dragged path and whether it is a folder; its names for `DragStart` come from `xscan::drag_items`. `DragShow` creates the `Stage`, calls `files.expect_drag`, then `ui.show`; a stage that cannot be made answers `Files { ok: false }`. `DragHide` = `ui.cancel()`; `DragDiscard` = `files.drop_drag()`. `LocalShare::new` takes the `Arc<dyn DragUi>`. `RemoteShare` with no helper answers `DragProbe` with `Probed(None)` and `DragShow` with `Files { ok: false }`.

- [ ] **Step 1: Failing tests** with a recording fake `DragUi`: `drag_show_stages_placeholders_and_shows_them` (the fake receives existing empty paths), `probe_is_answered_through_share_out`, `without_a_helper_a_probe_finds_nothing`, and `drag_replies_cross_the_helper_pipe` (`Probed` and `Files` through `serve`/`attach`).
- [ ] **Step 2:** fails. **Step 3:** implement. **Step 4:** passes; commit `feat: drag commands between engine and sharing`.

### Task 7: Engine, receiving side

**Files:** Modify `src/peer.rs`, `src/platform/macos.rs`, `src/platform/windows.rs`.

**Interfaces (consumes `DragState`, `ShareCmd`, `DragOut`; produces):** `platform::freeze_cursor()` / `platform::thaw_cursor()` — macOS: `lock_cursor` without hiding the cursor (anchor + `CGAssociateMouseAndMouseCursorPosition(0)`) and its inverse; Windows: no-ops (swallowing in the hook holds the cursor).

`Peer` holds `drag: Mutex<DragState>` and `fn drag_step(&self, input: Input)`, which runs the actions on the job thread in order (never on the hook thread): ShowSource→`ShareCmd::DragShow`, Press/Lift→`inj.button(Left, ..)` (not recorded in `held`; `Lift` waits until 150 ms after `Began`), Escape→`inj.key(0x1B, ..)`, Freeze/Thaw→platform, CancelSource→`DragHide`, CancelFiles/Discard→`DragDiscard`.

Wiring:
- `Msg::DragStart` while CONTROLLED → `Start`. `Msg::DragCancel` → `Cancel`.
- `Msg::MouseButton`: while `active()`, a Left up → `Release` and is not injected; while `frozen()`, any down → `Cancel`, swallowed. `Msg::Key` Esc down while `frozen()` → `Cancel`, swallowed.
- `leave`, `take_back`, `released`: `Leave` **before** `release_injected`.
- While `frozen()`: `apply_motion` moves `pos` and may `leave`, but injects nothing; `enter` keeps the cursor where it is and `pos` at it; in the hook, local moves and buttons are swallowed, a local button down or Esc → `Cancel`, and the edge does not cross.
- `disconnect`, `set_sharing(false)`, `on_desktop_changed` (lock screen, UAC) → `Cancel`.
- `share_out`: `Ready`→`SourceReady`, `Began`, `Ended`, `Files{ok:true}`→`FilesReady`, `Files{ok:false}`→`Cancel`. Each `Press` and `ShowSource` arms a 2 s timer that sends `Cancel` if the phase has not advanced.

- [ ] **Step 1:** Add `peer` tests for the two pure helpers this needs: `fn drag_takes_button(active: bool, frozen: bool, button: Button, down: bool) -> Option<Input>` (cases: inactive → None; active Left up → Release; frozen Right down → Cancel; dragging Right down → None).
- [ ] **Step 2:** fails. **Step 3:** implement the wiring. **Step 4:** full check passes; commit `feat: engine drives the receiving drag`.

### Task 8: macOS `DragUi`

**Files:** Create `src/dragui/macos.rs`; modify `src/platform/macos.rs` (`run_hook`), `Cargo.toml` (objc2-app-kit features for NSApplication, NSPanel, NSView, NSDragging*, NSPasteboard, NSWorkspace, NSScreen, NSImage, NSEvent; `dispatch2 = "0.3"`).

**Produces:** `pub struct MacUi` implementing `DragUi`.

- `run_hook`: the event tap moves to its own thread with its own run loop (`pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0)`); the main thread runs `NSApplication` with policy `Accessory`. UI calls reach the main thread with `DispatchQueue::main().exec_async`.
- `show`: borderless non-activating 40×40 `NSPanel`, nearly transparent, centred on the cursor (flip y by the first screen's height), then `Ready`. `mouseDown:` starts `beginDraggingSessionWithItems` with one `NSDraggingItem` per path (file icon from `NSWorkspace`), sends `Began`; `draggingSession:endedAtPoint:operation:` sends `Ended { dropped: operation != none }` and closes the panel.
- `arm` stores the drag pasteboard's `changeCount`; `probe` answers from `NSPasteboardNameDrag` at once: file URLs only if the count changed since `arm`.

- [ ] **Step 1:** Implement, following `spikes/dragdrop/src/mac.rs`.
- [ ] **Step 2:** Full check passes. Start the app; keyboard, mouse crossing, tray and Ctrl+Alt+Shift+Q still work (the run loop changed). Commit `feat: macOS drag window`.

### Task 9: Windows `DragUi`

**Files:** Create `src/dragui/windows.rs`; modify `Cargo.toml` (`Win32_System_Ole`, `Win32_System_Memory`, `Win32_System_SystemServices`, `Win32_System_Com_StructuredStorage`, `Win32_UI_Shell_Common`, `windows-core = "0.62"`).

**Produces:** `pub struct WinUi` implementing `DragUi`.

- One STA thread (`OleInitialize`, message loop); calls are posted to it. `SetProcessDPIAware` first (the helper is its own process).
- `show`: topmost tool window at the cursor, shown without activating, then `Ready`. `WM_LBUTTONDOWN` moves it off screen, sends `Began`, runs `DoDragDrop` with an `IDataObject` offering `CF_HDROP` and an `IDropSource`; then `Ended { dropped: effect == DROPEFFECT_COPY }`.
- `probe`: 100×100 window at alpha 1 with an `IDropTarget` under the cursor, nudge the mouse by 2 px and back, wait for `DragEnter` at most 150 ms, answer with the `CF_HDROP` paths or `None`. The window is destroyed 300 ms after a positive answer (the engine's Esc arrives meanwhile), at once after a negative one.
- `arm`: nothing.

- [ ] **Step 1:** Implement, following `spikes/dragdrop/src/win.rs`.
- [ ] **Step 2:** `cargo clippy --target x86_64-pc-windows-gnu --all-targets -- -D warnings` passes. Commit `feat: Windows drag windows`.

### Task 10: Engine, sending side

**Files:** Modify `src/peer.rs`.

**Consumes:** `dragstate::crossing`, `ShareCmd::{DragArm, DragProbe, DragSend}`, `DragOut::Probed`.

- A local Left down sends `DragArm`.
- At the edge (and for the switch hotkey), `crossing(left held, probing, now)`: `Probe` records the ratio and time, sends `DragProbe` and lets the event through; `Wait` lets it through; `Cross` is today's behaviour.
- A local Left up clears the probe.
- `Probed(found)` while the probe stands and Left is still held: with files, `inj.key(0x1B, true/false)` first; then `start_forwarding`, which sends in this order: `EnterScreen`, `DragStart { items }`, `ShareCmd::DragSend`, `ShareCmd::Push`. Without files, or if `drag_items` fails, cross as today.

- [ ] **Step 1: Failing test** `the_drag_goes_out_before_the_clipboard`: extract `fn start_messages(ratio: f32, items: Option<Vec<DragItem>>) -> Vec<Msg>` and assert `[EnterScreen]` without items and `[EnterScreen, DragStart]` with them.
- [ ] **Step 2:** fails. **Step 3:** implement. **Step 4:** full check passes; commit `feat: cross the edge with dragged files`.

### Task 12: Pull files back from the controlled computer (runs before Task 11)

Added after the final review. With one shared mouse, dragging a file on the controlled
computer back to the controlling one must carry it over. The controlled side probes and ends
its drag with Esc before handing control back; the controlling side starts the native drag
under the still-held physical button, and that button's release is the drop. The switch hotkey
and failsafe cancel such a drag instead of carrying it. Task 11 documents this too.

### Task 11: Both computers, documents

**Files:** Modify `README.md`, `README.ko.md`; delete `spikes/`, `dist/dragspike.exe`.

- [ ] **Step 1:** Build both, install on both computers, and check each row in **both directions**. The user runs the Windows side.

| Check | Expected |
|---|---|
| Drag a file and a folder to Finder / Explorer, release late | both arrive whole |
| Release immediately, 200 MB file | cursor stays; file arrives there |
| Drop into a messenger and a browser upload field | non-zero size |
| While waiting, cross back to the source computer | works; the drop still completes |
| While waiting, press Esc | nothing dropped, no stage left |
| Drag back across before releasing | drag cancelled on the target |
| Select text across the edge; drag a window title | behaves as before |
| Windows service mode, same first row | works |
| Keyboard, mouse, clipboard, "send files" | unchanged |

- [ ] **Step 2:** Add a short "drag and drop" section to both READMEs: what it does, copy only, not onto administrator windows or the lock screen, both computers need this version.
- [ ] **Step 3:** Delete the spike; full check; commit `docs: drag and drop`.

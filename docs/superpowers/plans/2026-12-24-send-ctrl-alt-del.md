# Send Ctrl+Alt+Del Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Raise the Ctrl+Alt+Del screen on the Windows PC from the other computer, by keys or tray menu.

**Architecture:** The engine asks the LocalKVM service through a per-engine named event; the service calls `SendSAS`. The engine gets the request from the injected keys or from a new protocol message sent by the other computer's tray menu.

**Tech Stack:** Rust, `windows` 0.62, Inno Setup.

**Spec:** `docs/superpowers/specs/2026-12-24-send-ctrl-alt-del-design.md`

## Global Constraints

- Branch `feature/ctrl-alt-del`; commit the spec and this plan first. No Claude co-author trailer.
- `protocol::VERSION` becomes 11; `Msg::SecureAttention` is the last variant.
- `sas.dll` is loaded at run time from System32 (`LoadLibraryExW` with `LOAD_LIBRARY_SEARCH_SYSTEM32`, `GetProcAddress("SendSAS")`), not linked: the MinGW cross build must keep working.
- Policy value: `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System`, DWORD `SoftwareSASGeneration`, bit 1.
- The release version is not part of this plan.
- After each task: `cargo test` and `cargo clippy --all-targets -- -D warnings`; for Windows code also `cargo clippy --target x86_64-pc-windows-gnu --all-targets -- -D warnings`.

## Review Focus

- Delete held down with Ctrl+Alt: one screen, not one per repeat (Task 2).
- Receiving side paused: nothing happens, from keys or menu (Task 2).
- Modifier mapping changed (e.g. Option mapped elsewhere): detection follows what is injected, not what was pressed (Task 2).
- No service (portable exe, setting off): one log line, keys still injected (Tasks 1, 2).
- Menu item when the peer is a Mac, disconnected or sharing is off: not shown (Task 3).

---

### Task 1: The service raises it when its engine asks

**Files:**
- Modify: `src/svcpolicy.rs`, `src/win/service.rs`

**Interfaces:**
- Produces: `svcpolicy::sas_event(pid: u32) -> String`; `win::service::request_secure_attention() -> anyhow::Result<()>` (called in the engine; `Err` when there is no service event).

- [ ] **Step 1: Test** in `svcpolicy`: `assert_eq!(sas_event(7), r"Global\LocalKVM.engine.7.sas")`. Run `cargo test sas_event`; expect a compile failure.
- [ ] **Step 2:** Add `sas_event`.
- [ ] **Step 3:** In `service.rs`, generalise `create_stop_event` to create a named event (name, manual reset) with `STOP_EVENT_SDDL` and the existing name-taken check. `Engine` gets `sas: OwnedHandle`, an auto-reset event created before `ResumeThread`.
- [ ] **Step 4:** `Engine::check` polls it with `WaitForSingleObject(.., 0)` while not closing, and calls `SendSAS(FALSE)`; log success of the call or why `sas.dll` could not be used.
- [ ] **Step 5:** `request_secure_attention` opens `sas_event(GetCurrentProcessId())` with `EVENT_MODIFY_STATE` and sets it.
- [ ] **Step 6:** Verify (Global Constraints) and commit `Raise the Ctrl+Alt+Del screen from the service`.

### Task 2: Message, command and key detection

**Files:**
- Modify: `src/protocol.rs`, `src/ipc.rs`, `src/conn.rs`, `src/peer.rs`

**Interfaces:**
- Consumes: `win::service::request_secure_attention()`.
- Produces: `Msg::SecureAttention`; `ipc::Command::SecureAttention`; `EngineLink::secure_attention(&self)` (default no-op).
- In `peer.rs`: `fn is_secure_attention(held: &HashSet<u16>, vk: u16, down: bool) -> bool`, `held` being the injected keys before this one.

- [ ] **Step 1: Tests.** `is_secure_attention`: true for Delete (0x2E) down with each of 0x11/0xA2/0xA3 and each of 0x12/0xA4/0xA5 held; false without Ctrl, without Alt, on release, and when 0x2E is already held. `conn`: `Command::SecureAttention` reaches the engine once (like `send_files_and_cancel_commands_reach_the_engine`). `protocol`: `Msg::SecureAttention` round-trips and `VERSION == 11`. Run `cargo test`; expect failures.
- [ ] **Step 2:** Add the variant, the command, the trait method and the version.
- [ ] **Step 3:** `Peer::secure_attention` (the command) sends `Msg::SecureAttention` over the link when sharing is on.
- [ ] **Step 4:** A `Peer` method raises it locally: nothing when sharing is off; on Windows call `request_secure_attention` and log an error; elsewhere nothing. Call it from `on_msg` for `Msg::SecureAttention` and from `inject_key` when `is_secure_attention` holds for the remapped `vk`, keeping the injection as it is.
- [ ] **Step 5:** Verify and commit `Send Ctrl+Alt+Del to the other computer (v11)`.

### Task 3: Tray menu item

**Files:**
- Modify: `src/gui/model.rs`, `src/gui/tray.rs`, `src/gui/mod.rs`, `src/gui/i18n.rs`

**Interfaces:**
- Consumes: `ipc::Command::SecureAttention`.
- Produces: `TrayItem::SecureAttention`; `T::MenuSecureAttention` = ("상대 컴퓨터에 Ctrl+Alt+Del 보내기", "Send Ctrl+Alt+Del to the other computer").

- [ ] **Step 1: Test** in `model`: the item is in the tray items for a Windows peer in `Connected`, `Forwarding` and `Controlled`; absent for a macOS peer, when disconnected, and with sharing off. Run; expect a failure.
- [ ] **Step 2:** Add the item near the send-files items, menu id `secure-attention`; a click sends the command the way `SendFiles` does.
- [ ] **Step 3:** Verify and commit `Add the Ctrl+Alt+Del menu item`.

### Task 4: Installer policy and documents

**Files:**
- Modify: `installer/windows/LocalKVM.iss`, `README.md`, `README.ko.md`, `SECURITY.md`

- [ ] **Step 1:** Installer, post-install: if bit 1 of `SoftwareSASGeneration` is clear, set it and write DWORD `AddedSoftwareSas`=1 under `HKLM\SOFTWARE\Local KVM`. A failure is logged with `Report`.
- [ ] **Step 2:** Uninstaller: when `AddedSoftwareSas` is 1, clear bit 1 (delete the value if 0 is left), then delete the `Local KVM` key.
- [ ] **Step 3:** READMEs: describe both ways and the Mac keys; drop "sending Ctrl+Alt+Del" from the unsupported list; protocol v11 with the new message and the v10 incompatibility note. SECURITY.md: the policy, as in the spec.
- [ ] **Step 4:** Commit `Allow services to send Ctrl+Alt+Del; document it`. The installer is compiled by CI.

## Verification on the real PC (user)

1. Install the CI-built setup on Windows and update the Mac app.
2. Control Windows from the Mac, press Control+Option+fn+delete: the Ctrl+Alt+Del screen appears and can be operated and left from the Mac.
3. From the Mac tray menu, send it with the cursor on the Mac.
4. Lock the PC and send it again.

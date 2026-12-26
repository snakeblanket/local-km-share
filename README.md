# local-kvm

**English** | [한국어](README.ko.md)

A software KVM that lets Windows and macOS computers on the same LAN share **each other's** mouse and keyboard, in the style of Mouse Without Borders. Push either mouse off the edge of its screen and the cursor moves to the other computer, and that keyboard now types there. It also works between two computers running the same OS. It ships as a single binary.

The two computers pair once with a **6-digit code**. After that, all traffic (keystrokes, clipboard, mouse movement) is encrypted. There is no server or client role. Computers on the same LAN find each other automatically (mDNS), and paired computers reconnect on their own whenever they start.

## Install

### macOS
1. Open `LocalKVM-<version>.dmg` and drag **LocalKVM** into the **Applications** folder.
2. Run LocalKVM from Applications. It has no Dock icon, only a menu bar icon. On first run a setup window opens.

### Windows
1. Run `LocalKVM-<version>-windows-x64-setup.exe` and accept the User Account Control prompt (it needs an administrator account). It installs into `Program Files\Local KVM`, registers the LocalKVM service and the firewall rule, adds Local KVM to the Start menu and starts it. A tray icon appears, and on first run a setup window opens. A per-user install of an earlier version is removed; your settings and pairing are kept. Updates show the same prompt once.
   - Prefer no installer? `LocalKVM-<version>-windows-x64.exe` is the same app as a single exe. Put it where it will stay before turning on "Open at login", which registers the exe at its current path.
2. If the files are not code-signed, the first run shows "Windows protected your PC". Click **More info** > **Run anyway**.

The setup window walks you through permissions and the firewall step by step.

### Admin windows and the lock screen (Windows)

With **Also control admin windows and the lock screen** on (Settings > General, on by default), the LocalKVM service runs the engine as SYSTEM, the way Mouse Without Borders does, so mouse and keyboard keep working in both directions over windows run as administrator, User Account Control prompts and the lock screen. The clipboard and file transfer stay in a helper with your own rights. Turned off, the app runs the engine itself with your rights. The portable exe has no service and always works that way. If the installed service cannot be used, the app does the same and says why under the toggle. Read [SECURITY.md](SECURITY.md) for what running as SYSTEM risks.

**Ctrl+Alt+Del:** while controlling Windows, press Ctrl+Alt+Del (Control+Option+fn+delete on a Mac keyboard with the default modifier mapping), or choose **Send Ctrl+Alt+Del to the other computer** in the menu. It needs the installed app with the setting above on; the installer allows services to send it (the `SoftwareSASGeneration` policy).

Not supported:
- The screen before anyone has logged in (after a restart).
- Remote Desktop sessions and several users at once: only the session at the screen and keyboard is served.
- Standard (non-administrator) Windows accounts.

## Running and pairing

On first run a 4-step setup opens: **Permissions → Find device → Connection code → Layout**. Run Local KVM on both computers and keep them on the same network. The **Troubleshooting** link at the bottom of the setup screens gives you the log, firewall setup (Windows) and engine restart even before the first connection.

1. **Permissions:** on macOS, turn on LocalKVM under **Accessibility** and **Input Monitoring** (use the **Open Settings** buttons; each is detected as soon as it's on). Allow **Local Network** when you are asked in the next step. On Windows, check **Private networks** in the "Allow access" prompt that appears shortly, and click Allow.
2. **Find device:** keep this screen (**Connect a new device**) open on both computers. When the other computer appears in the list, pick it. If it doesn't, use **Enter address manually** and type its IP address.
3. **Connection code:** the computer you picked shows a 6-digit code. Enter it on the computer where you picked it (the one in front of you). The code confirms it's the right computer before an encrypted connection is set up, and everything after that is encrypted. Three wrong codes end the request and you start over.
4. **Layout:** drag the other screen to the side of your screen where it sits. The other computer saves the opposite side automatically. Click **Done**, then push the mouse past that edge of your screen.

To add another computer later, click **Connect another device** in Settings. **Only one computer is trusted at a time**, so connecting a new one replaces the current one.

### Menu bar / tray menu

Open it from the menu bar icon (macOS) or the tray icon (Windows). Closing the window keeps the app running. The icon shows the connection status.

- **Sharing on:** when off, the connection stays up but all input stays on this computer and nothing crosses the edge.
- **Switch at the screen edge:** when off, pushing the cursor to the edge does nothing and only the switch hotkey moves control.
- **Switch hotkey:** `Ctrl+Alt+K` (Control+Option+K on a Mac). While you use this computer it hands control to the other one; while you control the other one it brings control back; while the other one controls this one it takes control. It works whether or not edge switching is on, and the key is not sent to the other computer. To change it, click **Switch hotkey** in Settings > General and press the new combination (one or more of Ctrl, Alt, Shift plus a letter, a digit or F1 to F12; Esc cancels). The same place turns it off or restores the default, and takes effect at once. `switch_hotkey` in `config.toml` (for example `"alt+shift+f9"`, or `"off"`) also works.
- **Share clipboard** (text, formatting, images, copied files)
- **Send files… / Send folder…:** pick several files (each up to 256 MiB) or one folder, and they are sent to the other computer, which saves them in its Downloads folder without asking. A folder arrives as a folder with its structure and empty sub-folders; a name already taken gets a number, like `report (1).pdf` or `Photos (1)`. At most 5,000 files and 2 GiB in one go; symbolic links are not followed, `.DS_Store`, `Thumbs.db` and `desktop.ini` are left out, and permissions, owners and modification times are not kept (a macOS `.app` bundle will not survive a transfer; zip it first). One batch at a time in each direction; the progress ("Receiving 3/12: a.jpg · 45%") shows under the status line in the menu, **Cancel transfer** stops it from either computer, and **Show received file** opens where the last batch went. It is off while the other computer is not connected or sharing is paused. One notification tells you when a batch arrived or failed, so you notice even with the menu icon hidden. A file that cannot be read or saved is skipped and counted; the rest go on.
- **Send Ctrl+Alt+Del to the other computer:** shown while a Windows computer is connected.
- **Settings…**
- **Quit:** the engine releases any pressed keys and buttons, unlocks the cursor and exits.
- **Reconnect…:** appears only when the other computer no longer trusts this one, or when a computer with the same name answers with a new device key (for example after a reinstall). It opens the steps to enter a connection code again.

### Drag and drop

Grab files or folders with the left button, take them past the screen edge (or press the switch hotkey) and drop them in any app on the other computer: Finder, Explorer, a messenger window, an upload field in a browser. It works from Mac to Windows and from Windows to Mac, and between two computers of the same OS. While controlling the other computer you can also grab a file there and push back past the edge: the same mouse brings it to your computer.

- It always copies. The originals are only read, never moved or deleted.
- You may release the button before the files have arrived. The cursor stays where you let go, and the drop happens when the last file is there. You can go back to the computer the files come from meanwhile (push towards the edge as usual, or press the switch hotkey); the drop still completes. A click or Esc cancels it. Files pulled back to your own computer have nowhere to go back to: the cursor stays until they arrive or you cancel.
- Going back to the source computer *before* releasing cancels the drag. For files pulled back from the controlled computer, only pushing past the edge carries them: the switch hotkey and the emergency escape cancel such a drag, and so does using the controlled computer's own mouse or keyboard.
- All or nothing: if one file cannot be read or sent, nothing is dropped and a notification says why. A drag with symbolic links or special files anywhere in it is refused (a macOS `.app` bundle, a `node_modules` folder with links); zip it first. `.DS_Store`, `Thumbs.db` and `desktop.ini` inside a folder are left out.
- The same limits as **Send files…**: 5,000 files and 2 GiB in one go, 256 MiB per file, one batch at a time in each direction. Over a limit, the drag ends where it started, a notification says why, and control still crosses.
- You cannot drop onto windows run as administrator, User Account Control prompts or the lock screen (Windows).
- Only files and folders cross: dragged text, images and links from a browser do not. Nothing happens while sharing is paused; **Share clipboard** does not matter.
- What you drop comes from a temporary folder (`LocalKVM-drag`), not the Downloads folder. Batches older than 7 days are deleted when the app starts.
- Both computers need a version with drag and drop (protocol v12).

### Settings

Settings are saved automatically: `config.toml` and the device key `identity.key` in `~/Library/Application Support/local-kvm/` on macOS and `%APPDATA%\local-kvm\` on Windows. See [config.example.toml](config.example.toml) for an example.

| Tab | Contents |
|---|---|
| Layout | Drag to change where the other screen is, **Disconnect**, **Connect another device** |
| Keyboard & mouse | Reverse scrolling, edge margin, modifier keys (Windows ↔ Mac), Korean/English key |
| General | This computer's name, open at login, language |
| Troubleshooting | Copy log, restart engine, device ID, **Set up firewall** (Windows), **Open permission settings** (macOS) |

- **Disconnect:** both computers delete each other's key. If they are connected, the other computer forgets this one too. To use them together again, start from Connect a new device.
- **Layout sync:** a layout changed while disconnected is sent to the other computer at the next connection. If both sides changed it, the layout of the computer with the smaller device ID wins. Reconnecting aligns both to the layout of the computer that asked to reconnect.
- **Code guessing protection:** every failed attempt waits one second, and after 10 failed attempts in total while **Connect a new device** is open, the computer stops accepting requests on its own. Only a computer with **Connect a new device** open accepts requests; any other computer silently refuses them.
- The GUI starts the same executable as its engine process (`local-kvm --supervised --config <path>`). The engine runs only in this form; there is no CLI mode.
- **v12 does not talk to v11 or older.** Update both computers to the same version. If one side is older, they don't connect and the log says "peer runs an older version".
- **v11 does not talk to v10 or older.** Update both computers to the same version. If one side is older, they don't connect and the log says "peer runs an older version".
- **v10 does not talk to v9 or older.** Update both computers to the same version. If one side is older, they don't connect and the log says "peer runs an older version".
- **v8 does not talk to v7 or older.** Update both computers to the same version. If one side is older, they don't connect and the log says "peer runs an older version".
- **v7 does not talk to v6 or older.** Update both computers to the same version. If one side is older, they don't connect and the log says "peer runs an older version".
- **v6 does not talk to v5.** Update both computers to the same version. If one side is older, they don't connect and the log says "peer runs an older version". The v5 `role`/`peer` settings are ignored, so pair once after updating.

### Troubleshooting

- **Windows firewall:** if the computers don't connect, click Settings > **Troubleshooting** > **Set up firewall** (a User Account Control prompt appears). To add the rule yourself, see [Firewall and permissions](#firewall-and-permissions) below.
- **macOS Local Network:** if the other computer doesn't appear in the list, check that LocalKVM is on under System Settings > Privacy & Security > **Local Network**. The Settings > **Troubleshooting** > **Open permission settings** button opens the **Accessibility** pane (turn on Local Network at the path above yourself). A self-built app with ad-hoc signing gets a new signature on every build, so you may need to turn the permissions on again. Release builds signed with a Developer ID keep them.
- **Connecting takes a long time:** check that the other computer is on, that Local KVM is running there, and that both are on the same Wi-Fi (network). If the app was reinstalled on the other computer, click **Reconnect…** and enter a connection code again. If the reinstalled computer has the smaller device ID, the other side can't tell and stays at "Connecting…"; pair again in that case too.
- If the engine keeps stopping, copy the log from **Troubleshooting** and look there.

## How it works

Each computer is always in one of three states.

| State | Meaning |
|---|---|
| Local | My input goes to me |
| Forwarding | My cursor crossed the `edge`: my input goes to the other computer and is blocked here |
| Controlled | The other computer's input is injected here |

- In Local, when the cursor reaches the `edge` of the whole desktop (all monitors), the computer sends `EnterScreen` and becomes Forwarding. The cursor is locked (held at the screen center on Windows, decoupled from the mouse on macOS) and only the movement is sent.
- The Controlled side hands control back with `LeaveScreen` when the injected cursor is pushed out past the same `edge`.
- **Using the Controlled computer's own mouse or keyboard** takes control back at once (moving the mouse 3 px or more, a click, a key press, a scroll). The other computer returns to Local.
- Injected input is never mistaken for local input. Windows tells them apart by the OS injected flag, macOS by a marker on injected events (`kCGEventSourceUserData`). That is also why cursor injection on Windows uses `SendInput` (absolute coordinates) instead of `SetCursorPos`.
- Key and button releases for keys or buttons pressed locally before the switch are passed through, not blocked, so no key stays stuck down.
- Clipboard: when the cursor moves to the other computer, the clipboard text of the computer it leaves goes into the other computer's clipboard. Text is shared (up to 1 MiB, line endings converted for the OS: CRLF/LF), together with its formatting when the source provides it (HTML and RTF, from a web page, mail, Word or Pages; the formats travel together and the receiving app picks the one it knows; over 3 MiB in total only the text is sent). An image such as a screenshot copied to the clipboard is shared too (as PNG, up to 16 MiB and 64 million pixels). An image is sent only when the clipboard holds no text. Input is not held up while an image is sent. Files and folders copied in Finder or Explorer are shared too: move the cursor across and paste there. They are sent in one go when control moves, up to 100 MB and 1,000 files; a bigger copy is not sent (a notice says so, and **Send files…** in the tray menu takes over). The files arrive in a temporary folder and are deleted the next time the app starts, so paste them before that. A cut counts as a copy, and the originals are never touched. To turn it off, set `clipboard = false` or turn off **Share clipboard** in the menu. The clipboard, too, is sent only over the encrypted channel.
- The emergency escape is `Ctrl+Alt+Shift+Q` (Control+Option+Shift+Q on a Mac) on the keyboard of the Forwarding computer. Control comes back at once and the other computer releases every pressed key and button.
- If nothing arrives over TCP for 5 seconds or the connection drops, both sides return to Local and release injected keys and buttons. Of the two paired computers, the one with the smaller `device_id` reconnects every 2 seconds.

## Layout of the source

```
src/
  main.rs            engine start: loads settings and device key, checks permissions, wires conn + peer
  config.rs          config.toml (settings + the one paired computer)
  identity.rs        device ID and X25519 static key (identity.key)
  conn.rs            role-less connection manager: discovery, pairing, reconnecting, layout sync, disconnect
  pairing.rs         6-digit-code SPAKE2 pairing
  secure.rs          Noise KK encrypted TCP channel + UDP key derivation
  udpcrypt.rs        AEAD for UDP mouse packets (no allocation)
  discovery.rs       mDNS advertise/browse (_lkvm._tcp)
  ipc.rs             GUI <-> engine JSON-line events/commands
  peer.rs            symmetric engine: Local/Forwarding/Controlled state machine, input injection, UDP
  protocol.rs        Msg (TCP) / MotionPacket (UDP), postcard serialization
  dragstate.rs       drag and drop decisions: the steps of a drag, whether a crossing asks what is dragged
  dragstage.rs       temporary folders that dragged files are received into
  dragui/            the OS side of a drag: finding what is dragged, starting the drag (Windows, macOS)
  peer/drag.rs       engine side of the receiving end of a drag
  peer/source.rs     engine side of the sending end of a drag
  input.rs           Edge, RawEvent, HookHandler, emergency escape shortcut detection
  keymap.rs          Windows VK <-> macOS keycode table, modifier remapping, Korean/English and Hanja keys
  net.rs             encrypted TCP writer (with heartbeats)
  clipboard.rs       clipboard (text, formatting and image) sharing worker
  clipbundle.rs      a clipboard item as it travels: text + HTML + RTF, limits, wire items
  cliprtf.rs         RTF on the system clipboard (Windows, macOS)
  blob.rs            chunked transfers: windowed sender, receiver state machine
  filexfer.rs        file batch sending and receiving worker (own thread, ids with the top bit set)
  xfile.rs           where received files go: safe names and paths, free names, Downloads folder
  xscan.rs           what to send: the picked files, a folder walked, or a copied file list, with the batch limits
  clipimg.rs         PNG encode/decode of clipboard images, with size limits
  gui/               setup and settings windows (egui) + tray/menu bar, runs the engine as a child process
  status.rs          cleanup on exit
  platform/windows.rs  SetWindowsHookExW (WH_MOUSE_LL/WH_KEYBOARD_LL), SendInput
  platform/macos.rs    CGEventTapCreate, CGEventCreate*Event + CGEventPost, Accessibility check
```

### Protocol (v12)

Both sides listen on TCP and UDP 24800. A connection starts with a plaintext `Hello` exchange; every message after that is encrypted.

| Stage | Message | Contents |
|---|---|---|
| Plaintext | `Hello` | Version, device ID, name, OS, port, intent (`Pair`/`Resume`). A version mismatch ends the connection here |
| Plaintext | `Accepted` / `PairRejected` | The listener's answer. `PairRejected` if it isn't in pairing mode or doesn't trust the device |
| Pairing | `PairSpake`, `PairSealed`, `PairFailed` | SPAKE2 with the 6-digit code; each side's device info is sealed under the key from the code and exchanged (at most 3 tries) |
| Handshake | Noise `KK_25519_ChaChaPoly_BLAKE2s` | Authenticated with the static keys saved at pairing. The dialer is the initiator |
| Encrypted TCP | `Heartbeat`, `EnterScreen`, `LeaveScreen`, `MouseButton`, `Key`, `ReleaseAll`, `Clipboard`, `ClipboardRich{items}`, `UdpStatus`, `Motion` | Same meaning as in v5. Split into 64 KiB records (at most 4 MiB) |
| Encrypted TCP | `SetLayout{edge}` | Where the other computer is, from the sender's view. The receiver stores the opposite side |
| Encrypted TCP | `Unpair` | The sender forgets this device; the receiver forgets the sender too |
| Encrypted TCP | `BlobStart{id, kind, len}`, `BlobChunk{id, data}`, `BlobAck{id, received}`, `BlobEnd{id}`, `BlobCancel{id}` | A chunked transfer (a clipboard image as PNG). Chunks are 32 KiB and at most 4 are unacknowledged, so keys and heartbeats queued behind them are not held up. One transfer per direction; a receiver refuses it while clipboard sharing is off or paused. `kind = File { batch, path }` is a file of a batch (up to 256 MiB; `path` is relative, `/` separated); its id has the top bit set, which tells it apart from the `Blob*` messages of an image |
| Encrypted TCP | `FilesOffer{batch, root, count, total, empty_dirs, clip, drag}`, `FilesReply{batch, accept, reason}`, `FilesDone{batch, sent, failed}`, `FilesCancel{batch, reason}` | A batch of files or a folder. The sender offers (at most 5,000 files, 5,000 empty folders, 10,000 folders in all, 2 GiB, 32 levels deep, and the empty-folder paths must fit in 1 MiB); the receiver accepts (making the root folder) or refuses with a reason (`busy`, `too_many`, `too_large`, `invalid`, `paused`, `disk`); the files follow one after another as `Blob*` transfers, and `FilesDone` ends the batch. A file that fails is skipped; `FilesCancel` from either side drops the whole batch (`reason` tells a failure such as `timeout` or `not_connected` from the user's own cancel). The receiver checks every path (no `..`, absolute or drive paths, nothing outside the root) and holds the sender to the offer. With `clip` the batch is a copied file list for the clipboard: `root` is `clip`, at most 100 MiB and 1,000 files, and the receiver keeps it in a temporary folder and puts the top-level items on its clipboard only when every file arrived. With `drag` (v12) it is the files of the `DragStart` sent before: `root` is `drag`, the batch limits above apply, and the receiver keeps it in a temporary folder and lets the drop happen only when every file arrived |
| Encrypted TCP | `DragStart{items}`, `DragCancel` | Files are being dragged across (v12). `DragStart` names the top-level items (`name`, `dir`) and follows `EnterScreen`, or `LeaveScreen` when the files are pulled back; the receiver starts a real file drag at the cursor, and the batch follows as `FilesOffer` with `drag`. `DragCancel` says the files will not come |
| Encrypted TCP | `SecureAttention` | Raise the Ctrl+Alt+Del screen (Windows with the service; ignored while paused) |
| UDP | `session \| seq \| ChaCha20-Poly1305` | Mouse movement/scroll. Keys derived from the handshake, new keys per session |
| UDP | Encrypted packet with zero movement | Keepalive every second (keeps firewall state and confirms UDP arrives). Only authenticated packets count as UDP received |

- The receiver drops UDP packets that fail authentication, whose `seq` is older than the last one, or that come from another `session` or another IP.
- A connection counts as up only after the first encrypted message arrives, so replaying an intercepted handshake does not connect.
- Scroll units are 1/120 notch (the Windows convention).

## Building

You need Rust (stable): <https://rustup.rs>

```
cargo build --release          # build natively on each OS
cargo test                     # unit tests
```

The output is `target/release/local-kvm` (`local-kvm.exe` on Windows). Building natively on Windows needs the MSVC toolchain (Visual Studio Build Tools).

You can also build the Windows exe on a Mac (MinGW cross build, output `dist/windows/local-kvm.exe`):

```
brew install mingw-w64
rustup target add x86_64-pc-windows-gnu
./scripts/build-windows.sh
```

## Making release builds

How to make the signed, notarized macOS DMG and the Windows exe is described in [docs/RELEASE.md](docs/RELEASE.md). Without the local signing settings (`scripts/release.local.env`), `./scripts/bundle-macos.sh` makes an ad-hoc build that only works on your own Mac.

## Firewall and permissions

- Both computers must accept **TCP and UDP 24800**, plus **mDNS (UDP 5353)** for finding devices. If UDP 24800 is blocked, mouse movement goes over the encrypted TCP connection instead (the log shows a warning), but UDP is smoother. If mDNS is blocked, you can pair by entering the other computer's address manually.
- On Windows, allowing **Private networks** in the "Allow access" prompt that appears when the engine first opens a connection is enough (it's a per-program rule, so it covers all the ports above). To add it yourself, in an administrator PowerShell:
  ```
  New-NetFirewallRule -DisplayName "local-kvm" -Direction Inbound -Program "C:\path\to\local-kvm.exe" -Action Allow -Profile Private
  ```
- On macOS, turn on LocalKVM under System Settings > Privacy & Security > **Accessibility** and **Input Monitoring**. Without them the setup window shows how. Allow the "Accept incoming connections" and "Local Network" prompts when they appear.
- On Windows, with the portable exe or the service toggle off, input may not reach windows running as administrator (Task Manager, UAC prompts and so on). See [Admin windows and the lock screen](#admin-windows-and-the-lock-screen-windows).

Local KVM checks GitHub for a newer release about once a day (it sends a plain request to the GitHub API for the latest release of this repository, nothing else) and shows "Update available" in the menu when there is one. Turn it off with **Check for updates** in Settings > General, or press **Check now** there to check at once and see whether you have the latest version.

When the release carries a package signed by the project's update key, the app also downloads it in the background (from this repository's releases only), checks the signature with the key built into the app, and the menu then offers **Update and restart**. Nothing is installed or restarted until you choose it. If the check fails, the file is not installed and the menu opens the release page as before. A version run from `target/` or ad-hoc signed cannot update itself.

Set the log level with the environment variable `RUST_LOG=debug` (the engine log is shown on the Troubleshooting tab in Settings). On Windows this applies only with the service setting off; in service mode the variable is ignored.

## Key mapping

Modifier keys are swapped only when the two computers run different OSes, and **the settings of the receiving (Controlled) computer** apply. By default keys in the same keyboard position are paired: `Ctrl↔Control`, `Alt↔Option`, `Win↔Command` (left with left, right with right), and the same table is used in both directions.

- Controlling Windows from a Mac keyboard: Command types the Windows key, Option types Alt, Control types Ctrl.
- Controlling a Mac from a Windows keyboard: Ctrl types Control, the Windows key types Command.
- To use Command like Windows Ctrl, set `lctrl = "command"` and `lwin = "control"` on the receiving side.

Change these in `[keymap]` in `config.toml` or on the **Keyboard & mouse** tab in Settings. The key table assumes a US layout; edit `PAIRS` in `src/keymap.rs` to change it.

Korean keyboards: the Windows Korean/English key (including when it sits where the right Alt is) is typed on the Mac as `Control+Space` (default), Caps Lock or F18, depending on the Mac's `[keymap] hangul` setting, and the Hanja key becomes `Option+Return`. With `hangul = "capslock"` on the Windows side, the Mac's Caps Lock becomes the Korean/English key on Windows.

## Known limitations

- Only two computers connect at a time.
- With several monitors, the OS display arrangement is used as is. The cursor moves freely between my own monitors and crosses to the other computer only at the outer `edge` of the whole desktop, and only from a monitor that touches that edge. A change in the monitor arrangement is picked up within a couple of seconds, without reconnecting.
- Keys not in the table are ignored by the receiver. While a Mac is sending input, such keys (fn and so on) don't reach the Mac either. The keypad Enter key is mapped (from 0.5.4, on both computers) and arrives as keypad Enter, not as Return.
- Mac scrolling is sent with the "natural scrolling" setting already applied. If the direction feels reversed, set `invert_scroll_y = true` on the receiving side.

## License

[MIT](LICENSE)

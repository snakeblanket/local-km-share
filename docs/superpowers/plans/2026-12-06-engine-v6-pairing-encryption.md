# Engine v6: Pairing, Encryption, Discovery Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The engine (child process of the GUI) finds the other machine by mDNS, pairs with a 6-digit code, encrypts all TCP and UDP traffic, connects without roles, syncs the layout edge, and talks to the GUI over JSON-line IPC.

**Architecture:** New focused modules (`identity`, `pairing`, `secure`, `udpcrypt`, `discovery`, `ipc`) under `src/`; `peer.rs` keeps the Local/Forwarding/Controlled state machine but its connection code moves to `conn.rs`, which runs one session at a time. This is plan 1 of 2; plan 2 (GUI onboarding, tray panel, settings window, icons, i18n, firewall helper) consumes the IPC defined here.

**Tech Stack:** Rust 2021; new crates `snow 0.10` (Noise KK), `spake2 0.4` (PAKE), `chacha20poly1305 0.10`, `hkdf 0.12` + `sha2 0.10`, `mdns-sd` (latest 0.x that builds on stable and x86_64-pc-windows-gnu), `serde_json 1`, `rand 0.8`. Pick the newest *stable* (non-pre-release) versions that compile together.

**Spec:** `docs/superpowers/specs/2026-12-06-onboarding-ui-design.md`

## Global Constraints

- Protocol `VERSION = 6`; a v5 peer is refused at Hello with a message naming both versions.
- Port 24800 TCP+UDP on both machines; mDNS service type `_lkvm._tcp.local.`, TXT keys `id`, `os`, `v`.
- Pairing code: 6 decimal digits; 3 wrong attempts end the pairing request.
- Pairing prompts appear only while the responder's GUI has sent `PairingMode{on:true}`; otherwise `PairRequest` is answered `PairRejected` with nothing shown.
- Noise pattern `Noise_KK_25519_ChaChaPoly_BLAKE2s`; dialer is initiator.
- Resume dial rule: the device with the lexicographically smaller `device_id` dials, the other only accepts.
- Only one trusted peer is stored; pairing a new one replaces it (GUI confirms first, engine just replaces).
- No plaintext path: every `Msg` after Hello/pairing goes through the secure channel; UDP motion is AEAD-encrypted.
- Files in the config dir (`~/Library/Application Support/local-kvm/`, `%APPDATA%\local-kvm\`): `config.toml`, `identity.key` (mode 0600 on macOS).
- Engine only runs as `local-kvm --supervised --config <path>`; `--role/--peer/--edge`, `Role`, cwd `config.toml` lookup and the `--no-default-features` build are removed.
- Mouse latency must not grow noticeably: UDP encrypt/decrypt stays allocation-free on the hot path.
- Existing safety (release held keys on disconnect, failsafe Ctrl+Alt+Shift+Q, 5 s timeout) unchanged.

## Review Focus

1. Wrong code typed three times → initiator gets `PairResult{ok:false, error:"wrong_code"}` after each, connection closed after the third; no key stored on either side.
2. Stored peer reconnects with a different static key (reinstall) → Noise KK fails; engine emits `TrustBroken{peer_id}` once and stops auto-reconnecting until `Pair` or `Unpair`.
3. A clipboard of ~1 MiB crosses the encrypted TCP channel intact (needs chunking: Noise messages max 65535 bytes).
4. Replayed or forged UDP packet (old seq, wrong session, flipped byte) → dropped without moving the cursor.
5. `PairRequest` from a third machine while not in pairing mode → `PairRejected`, no IPC event emitted.

---

### Task 1: Remove roles and CLI flags; v6 config and device identity

**Files:**
- Modify: `src/config.rs`, `src/main.rs`, `Cargo.toml`, `config.example.toml`
- Create: `src/identity.rs`

**Interfaces:**
- Produces: `config::Settings { device_name: String, clipboard: bool, invert_scroll_x: bool, invert_scroll_y: bool, edge_inset: i32, keymap: ModMap, peer: Option<PeerRecord> }`, `config::PeerRecord { id: String, name: String, os: Os, public_key: [u8; 32], edge: Edge, last_addr: Option<SocketAddr> }`, `Settings::load(path: &Path) -> Result<Settings>`, `Settings::save(&self, path: &Path) -> Result<()>`, `config::config_dir() -> PathBuf`; `identity::Identity { device_id: String, private_key: [u8; 32], public_key: [u8; 32] }`, `Identity::load_or_create(dir: &Path) -> Result<Identity>`.

- [ ] **Step 1: Write failing tests** in `config.rs`: `settings_roundtrip` (save then load equals, including a `PeerRecord` with `public_key` serialized as 64-char hex), `v5_config_is_ignored_gracefully` (a file with `role = "client"` and `peer = "1.2.3.4:24800"` loads with `peer == None` and defaults). In `identity.rs`: `identity_persists` (two `load_or_create` on the same temp dir return the same `device_id` and keys; `device_id` is 16 lowercase hex chars), `identity_file_is_private` (`#[cfg(unix)]` mode `0o600`).
- [ ] **Step 2: Run** `cargo test config identity` → FAIL (types missing).
- [ ] **Step 3: Implement.** `Cli` keeps only `--config <path>` and `--supervised`; `main` with no args runs the GUI, otherwise requires both flags. Keys from `snow::Builder::generate_keypair()`. Default `device_name`: macOS `scutil --get ComputerName`, Windows `COMPUTERNAME`, fallback `"Computer"`. Remove `Role` and `DEFAULT_*_BIND`; the `gui` feature becomes non-optional (drop `[features]` and the README's `--no-default-features` line).
- [ ] **Step 4: Run** `cargo test` → PASS (fix compile errors in `peer.rs`/`gui.rs` minimally: `gui.rs` may be stubbed to a placeholder window until plan 2; `peer.rs` temporarily uses `settings.peer.edge`).
- [ ] **Step 5: Commit** `refactor: drop roles and CLI flags, add v6 settings and device identity`

### Task 2: Pairing with SPAKE2

**Files:**
- Create: `src/pairing.rs`
- Modify: `src/protocol.rs`

**Interfaces:**
- Consumes: `Identity`, `Os` (Task 1).
- Produces: `pairing::Introduce { device_id: String, name: String, os: Os, public_key: [u8; 32] }`; `pairing::respond<S: Read + Write>(s: &mut S, me: &Introduce, code: &str) -> Result<Introduce, PairError>`; `pairing::initiate<S: Read + Write>(s: &mut S, me: &Introduce, code: &str) -> Result<Introduce, PairError>`; `enum PairError { WrongCode, Io(io::Error), Protocol(String) }`; `pairing::new_code() -> String` (6 digits, uniform, from `rand::rngs::OsRng`). Protocol messages added to `Msg`: `PairRequest`, `PairRejected`, `PairSpake { msg: Vec<u8> }`, `PairSealed { nonce: [u8; 12], ct: Vec<u8> }`, `PairFailed`.

- [ ] **Step 1: Write failing tests** using a `std::os::unix::net::UnixStream::pair()` (or two loopback `TcpStream`s for portability) with each side on its own thread: `same_code_pairs` (each side gets the other's `Introduce` exactly), `wrong_code_fails_both_sides` (both return `Err(PairError::WrongCode)`), `new_code_format` (1000 codes all match `^[0-9]{6}$`).
- [ ] **Step 2: Run** `cargo test pairing` → FAIL.
- [ ] **Step 3: Implement.** `Spake2::<Ed25519Group>::start_symmetric(&Password::new(code), &Identity::new(b"lkvm-pair-v6"))`; exchange `PairSpake`; derive `k = HKDF-SHA256(spake_key, info="lkvm pair seal")`; each side sends its `Introduce` as `PairSealed` (postcard-encoded, ChaCha20-Poly1305 under `k`, random nonce); a decrypt failure → send `PairFailed`, return `WrongCode`; receiving `PairFailed` → `WrongCode`.
- [ ] **Step 4: Run** `cargo test pairing` → PASS.
- [ ] **Step 5: Commit** `feat: SPAKE2 pairing with 6-digit code`

### Task 3: Encrypted TCP channel (Noise KK, chunked records)

**Files:**
- Create: `src/secure.rs`
- Modify: `src/protocol.rs` (expose `encode_msg(&Msg, &mut Vec<u8>)` / `decode_msg(&[u8])` without framing), `src/net.rs`

**Interfaces:**
- Consumes: `Identity`, `PeerRecord.public_key`.
- Produces: `secure::handshake(stream: &mut TcpStream, me: &Identity, peer_pub: &[u8; 32], initiator: bool) -> Result<Keys, HandshakeError>` where `HandshakeError::{BadPeerKey, Io(io::Error), Protocol(String)}`; `secure::Keys { tx: SecureWriter, rx: SecureReader, udp: UdpKeys }`; `SecureWriter::write_msg(&mut self, w: &mut impl Write, m: &Msg) -> io::Result<()>`; `SecureReader::read_msg(&mut self, r: &mut impl Read) -> io::Result<Msg>`; `UdpKeys { send: [u8; 32], recv: [u8; 32] }`.

- [ ] **Step 1: Write failing tests** over loopback `TcpListener`: `kk_roundtrip` (initiator and responder exchange `Key`, `Motion`, and `Clipboard{text: "가".repeat(400_000)}` (~1.2 MB) intact both ways), `wrong_static_key_rejected` (responder expects key A, initiator uses key B → both get `HandshakeError::BadPeerKey` or `Io`, never `Ok`), `tampered_record_rejected` (flip one ciphertext byte via a proxy buffer → `read_msg` returns `InvalidData`), `udp_keys_mirror` (initiator.send == responder.recv and vice versa).
- [ ] **Step 2: Run** `cargo test secure` → FAIL.
- [ ] **Step 3: Implement.** Use `snow::StatelessTransportState` so writer and reader own separate nonce counters (they run on different threads). Record = `u16 BE len` + Noise ciphertext (≤ 65535). A message = first record carries `u32 BE total_len` + up to 65519 − 4 plaintext bytes, following records carry the rest; reject `total_len > MAX_FRAME`. UDP keys: `HKDF-SHA256(ikm = handshake_hash, info = "lkvm udp i->r" / "lkvm udp r->i")`. Writer thread in `net.rs` takes `SecureWriter`.
- [ ] **Step 4: Run** `cargo test secure` → PASS.
- [ ] **Step 5: Commit** `feat: Noise KK encrypted TCP channel`

### Task 4: Encrypted UDP motion packets

**Files:**
- Create: `src/udpcrypt.rs`
- Modify: `src/protocol.rs`

**Interfaces:**
- Consumes: `UdpKeys` (Task 3).
- Produces: `udpcrypt::seal(key: &[u8; 32], session: u32, seq: u32, m: &MotionPacket, out: &mut [u8; 64]) -> usize`; `udpcrypt::open(key: &[u8; 32], session: u32, buf: &[u8]) -> Option<MotionPacket>`. Wire: `session u32 BE | seq u32 BE | ciphertext+tag`, AAD = first 8 bytes, nonce = `[0;8] ++ seq BE`. Keepalive stays the 1-byte `0xFF`.

- [ ] **Step 1: Write failing tests**: `seal_open_roundtrip`, `wrong_session_rejected`, `flipped_byte_rejected`, `keepalive_not_motion` (`open(KEEPALIVE)` is `None`), `no_alloc_size` (sealed length ≤ 64).
- [ ] **Step 2: Run** `cargo test udpcrypt` → FAIL.
- [ ] **Step 3: Implement** with `ChaCha20Poly1305::encrypt_in_place_detached` on a stack buffer; replay protection stays in `peer.rs` (`seq_newer`).
- [ ] **Step 4: Run** `cargo test udpcrypt` → PASS.
- [ ] **Step 5: Commit** `feat: AEAD-encrypted UDP motion`

### Task 5: IPC between GUI and engine

**Files:**
- Create: `src/ipc.rs`
- Modify: `src/status.rs` (stdin is now the command stream; EOF still triggers cleanup + exit)

**Interfaces:**
- Produces (serde JSON, one object per line, `#[serde(tag = "type")]`):
  - Engine → GUI `enum Event { Status { state: State }, Found { id, name, os, addr: String }, Lost { id }, PairCode { code }, PairNeedsCode { peer_name }, PairResult { ok: bool, error: Option<String> }, Paired { peer: PeerSummary }, TrustBroken { peer_id }, LayoutChanged { edge: Edge }, Unpaired, Log { line } }`, `enum State { Searching, Connecting, Connected, Forwarding, Controlled, Paused, NeedsRepair }`, `PeerSummary { id, name, os, edge }`.
  - GUI → engine `enum Command { PairingMode { on: bool }, Pair { id: Option<String>, addr: Option<String> }, EnterCode { code }, SetEdge { edge }, Unpair, SetSharing { on: bool }, ReloadSettings }`.
  - `ipc::emit(ev: &Event)` writes a line to **stdout** (logs stay on stderr as `Log` events forwarded by the GUI pump); `ipc::commands() -> Receiver<Command>` (reader thread on stdin; EOF → existing shutdown hook).
- [ ] **Step 1: Write failing tests**: `event_json_shape` (`Status{Connected}` serializes to `{"type":"Status","state":"Connected"}`), `command_roundtrip` for every `Command` variant, `unknown_command_ignored` (garbage line → skipped, reader continues).
- [ ] **Step 2: Run** `cargo test ipc` → FAIL.
- [ ] **Step 3: Implement**; replace every `status::emit("...")` call site with `ipc::emit(&Event::Status{..})`.
- [ ] **Step 4: Run** `cargo test` → PASS.
- [ ] **Step 5: Commit** `feat: JSON-line IPC between GUI and engine`

### Task 6: mDNS discovery

**Files:**
- Create: `src/discovery.rs`

**Interfaces:**
- Consumes: `Identity`, `Settings.device_name`, `Os`.
- Produces: `discovery::Discovery::start(me: &Identity, name: &str, port: u16) -> Result<Discovery>`; `Discovery::events(&self) -> Receiver<Seen>`; `enum Seen { Found { id, name, os: Os, addr: SocketAddr }, Lost { id } }`; own `device_id` is filtered out; only TXT `v=6` entries reported.
- [ ] **Step 1: Write failing test** `#[ignore = "needs multicast"]` `finds_second_instance` (two `Discovery` with different identities on the same host see each other within 5 s), plus a plain unit test `txt_parse` for TXT → `Seen::Found` (rejects missing `id`, `v != 6`).
- [ ] **Step 2: Run** `cargo test discovery` → FAIL; `cargo test discovery -- --ignored` → FAIL.
- [ ] **Step 3: Implement** with `mdns_sd::ServiceDaemon` (register + browse `_lkvm._tcp.local.`), prefer IPv4 addresses.
- [ ] **Step 4: Run** both commands → PASS (ignored test run manually on this Mac; ledger the result).
- [ ] **Step 5: Commit** `feat: mDNS discovery`

### Task 7: Roleless connection manager and engine integration

**Files:**
- Create: `src/conn.rs`
- Modify: `src/peer.rs`, `src/protocol.rs`, `src/net.rs`, `scripts/bundle-macos.sh` (Info.plist), `README.md`, `config.example.toml`

**Interfaces:**
- Consumes: everything above.
- Produces: `conn::run(engine: Arc<dyn EngineLink>, id: Identity, settings: Arc<Mutex<Settings>>, cmds: Receiver<Command>, port: u16, events: Sender<Event>)` (`port` and `events` injectable so tests run two cores on one host on different ports and assert on emitted events; production passes 24800 and a sender that calls `ipc::emit`); `Msg` gains `Hello { version, device_id, name, os, udp_port, intent: Intent }` with `enum Intent { Pair, Resume }`, plus `SetLayout { edge: Edge }` (sender's edge; receiver stores `edge.opposite()`), `Unpair`.
- Behavior to implement (each has a test below): both sides listen on 24800; with a stored peer, the smaller `device_id` dials its `last_addr` or the mDNS address, retrying every 2 s; Hello `Resume` → Noise KK with stored key; KK failure because of a different key → `TrustBroken`, `State::NeedsRepair`, stop dialing; Hello `Pair` while not in pairing mode → `PairRejected`; in pairing mode → `PairCode` event, run `respond`; `Command::Pair` → dial, `PairNeedsCode`, wait for `EnterCode` (up to 3 attempts), `initiate`; on success store `PeerRecord` (replacing any old one), emit `Paired`, continue on the same TCP connection with KK as initiator; `SetEdge` → save + send `SetLayout`; received `SetLayout` → save opposite, emit `LayoutChanged`; `Unpair` → send `Unpair` if connected, delete peer, emit `Unpaired`; received `Unpair` → delete peer, emit `Unpaired`; `SetSharing{on:false}` → `State::Paused`, hook passes everything through and edge crossing is disabled.
- [ ] **Step 1: Write failing tests** in `conn.rs` driving two `conn` cores over loopback with a fake engine trait (`trait EngineLink { fn on_connected(..); fn on_msg(..); fn on_disconnected(); }` so no OS hooks are needed): `pair_then_session` (pair with right code → both store each other, `Connected` on both), `wrong_code_three_times` (Review Focus 1), `rejects_pair_outside_pairing_mode` (Review Focus 5: no event on responder), `trust_broken_on_new_key` (Review Focus 2), `layout_mirrors` (A `SetEdge{Right}` → B stores `Left`, emits `LayoutChanged{Left}`), `unpair_both_sides`, `smaller_id_dials` (larger id never initiates a TCP connect).
- [ ] **Step 2: Run** `cargo test conn` → FAIL.
- [ ] **Step 3: Implement**; `peer.rs` keeps the state machine and hook logic, takes its `edge` from `Settings.peer`, uses `udpcrypt` for UDP, `SecureWriter` for TCP; `apply_motion` path unchanged otherwise. Info.plist gets `NSLocalNetworkUsageDescription` ("다른 컴퓨터를 찾고 마우스·키보드를 공유하려면 로컬 네트워크 접근이 필요합니다.") and `NSBonjourServices` = `["_lkvm._tcp"]`. README: remove CLI section and roles; document pairing and that v6 does not talk to v5.
- [ ] **Step 4: Run** `cargo test` (all) → PASS; `cargo check --target x86_64-pc-windows-gnu` → no errors; `cargo build --release` → OK.
- [ ] **Step 5: Manual end-to-end** (two processes on this Mac cannot both bind 24800; run one engine here and one on the Windows machine if available, else ledger as not run): pair with code, move cursor across, type, copy/paste text.
- [ ] **Step 6: Commit** `feat: roleless encrypted connection with pairing, layout sync and unpair`

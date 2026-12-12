# 파일 보내기 (2단계) 구현 계획

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 트레이 메뉴 "파일 보내기…"로 고른 파일 하나를 상대 컴퓨터의 다운로드 폴더로 보낸다(확인 창 없음, 최대 256 MiB).

**Architecture:** 기존 조각 전송 계층(`blob.rs`, 프로토콜 v7 그대로)에 파일 읽기/쓰기만 얹는다. 이미지(클립보드 워커)와 섞이지 않도록 **파일 전용 워커(`filexfer.rs`)** 를 따로 두고, 두 흐름이 같은 `Blob*` 메시지를 쓰므로 **전송 id 최상위 비트(`FILE_ID_BIT`)** 로 라우팅한다. GUI는 파일 선택 창만 맡고(`Command::SendFile`), 엔진이 읽고 쓰며 진행을 `Event::File`로 알린다(GUI와 엔진은 별도 프로세스, JSON-line IPC).

**Tech Stack:** Rust 2021, 기존 `blob.rs`/`peer.rs`/`ipc.rs`/`gui`, 새 의존성 `rfd`(파일 선택 창).

**Spec:** `docs/superpowers/specs/2026-12-12-image-clipboard-and-file-transfer-design.md` (「파일 보내기 (2단계, 확정)」)

## Global Constraints

- 프로토콜 버전은 올리지 않는다(v7 그대로). 새 `Msg` 변형을 만들지 않는다. `BlobKind::File { name }`은 이미 와이어 형식에 있다.
- 파일 상한 **256 MiB**(`MAX_FILE`), **방향당 한 건**(파일끼리), 대기열 없음, 한 번에 파일 1개.
- 조각 32KB·창 4개·확인 2조각·정체 15초·확인 대기 10초는 이미지와 같은 상수(`protocol.rs`)를 쓴다.
- 받기는 **일시 중지일 때만 거절**한다. "클립보드 공유" 토글은 파일에 영향이 없다.
- 받은 파일은 다운로드 폴더(없으면 홈 폴더)에 `*.lkvm-part` 임시 파일로 받다가 끝나면 최종 이름으로 바꾼다. 실패·취소·끊김이면 임시 파일을 지운다.
- 이름은 상대가 보낸 값이므로 신뢰하지 않는다(경로 탈출 금지).
- 새 의존성은 `deny.toml` 라이선스 허용 목록과 Windows(mingw 크로스, MSVC 정적 CRT)·macOS 빌드를 통과해야 한다. 커밋 메시지·PR에 Claude 표시를 넣지 않는다.
- 알림: OS 알림 라이브러리는 추가하지 않는다. 진행·완료·실패는 트레이의 둘째 줄과 로그에 표시하고, 받은 파일은 트레이의 "받은 파일 보기"로 연다.

## Review Focus

- 보낸 이름이 `../../x`, `C:\a\b.txt`, `CON`, `a.`/`a `, 빈 이름, 아주 긴 이름, 제어 문자일 때 다운로드 폴더 밖에 쓰지 않고 안전한 이름으로 저장한다(Task 3).
- `len`보다 많이 보내거나 적게 보내고 끝내면 임시 파일이 남지 않는다(Task 3).
- 보내는 도중 파일이 줄거나(읽기가 짧아짐) 지워지면 취소하고 실패로 알린다(Task 4).
- 전송 중 일시 중지·연결 끊김이면 양쪽이 취소하고 임시 파일을 지운다(Task 5).
- 이미지와 파일이 동시에 오가도 서로의 `Chunk/Ack/Cancel`을 건드리지 않는다(Task 5, id 비트).

---

### Task 1: 의존성 확인 (`rfd`)

**Files:**
- Modify: `Cargo.toml`, `Cargo.lock`

**Interfaces:**
- Produces: `rfd::FileDialog`을 쓸 수 있다(Task 6이 사용).

- [ ] **Step 1: `Cargo.toml`에 `rfd = { version = "0.18", default-features = false }`를 추가한다.** macOS/Windows에서는 기본 기능이 필요 없다(`xdg-portal`·`wayland`는 Linux용). Linux 빌드는 지원 대상이 아니다.
- [ ] **Step 2: 확인한다.** Run: `cargo build && cargo deny --all-features check && cargo clippy --all-targets -- -D warnings`
  Expected: 모두 통과. `cargo deny`가 라이선스(허용 목록 밖)로 실패하면 어떤 크레이트인지 적고, 그 크레이트만 `deny.toml` `[licenses]`에 근거와 함께 추가할지 판단한다. 허용 목록 밖의 copyleft면 `rfd`를 쓰지 않고 Task 6의 선택 창을 macOS `osascript`/Windows `powershell` 호출로 바꾸는 것을 계획 변경으로 기록한다.
- [ ] **Step 3: Windows 대상 점검.** Run: `cargo tree --target x86_64-pc-windows-msvc -i rfd` 로 Windows에서 끌려오는 의존성을 확인하고, 기존 `windows = 0.58` 외 큰 추가(예: GTK, 별도 런타임 DLL 요구)가 없는지 본다. 없으면 통과(실제 Windows 컴파일은 CI의 Test(windows)·Windows installer가 확인한다).
- [ ] **Step 4: Commit** — `git add Cargo.toml Cargo.lock && git commit -m "Add rfd for the file picker"`

---

### Task 2: 프로토콜 상수와 IPC 형식

**Files:**
- Modify: `src/protocol.rs`, `src/ipc.rs`
- Test: 같은 파일의 `tests`

**Interfaces:**
- Produces (`protocol.rs`): `pub const MAX_FILE: u64 = 256 * 1024 * 1024;` `pub const FILE_ID_BIT: u32 = 0x8000_0000;` `pub fn is_file_id(id: u32) -> bool`
- Produces (`ipc.rs`):
  - `Command::SendFile { path: String }`
  - `Event::File { dir: FileDir, name: String, state: FileState }`
  - `#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)] pub enum FileDir { Send, Recv }`
  - `#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)] pub enum FileState { Progress { done: u64, total: u64 }, Done { path: Option<String> }, Failed { reason: String } }` — `Done.path`는 받은 쪽만 값이 있다. `reason`은 영문 키: `"busy"`, `"too_large"`, `"unreadable"`, `"not_connected"`, `"paused"`, `"cancelled"`, `"disk"`, `"timeout"`.

- [ ] **Step 1: 실패하는 테스트.** `protocol.rs`: `file_ids_are_told_apart_from_image_ids` — `is_file_id(FILE_ID_BIT | 1)`는 참, `is_file_id(1)`·`is_file_id(0x7fff_ffff)`는 거짓. `ipc.rs`: `send_file_command_roundtrips`와 `file_event_roundtrips`(세 `FileState`와 두 `FileDir`를 JSON으로 왕복해 같음을 확인, 기존 이벤트 테스트 스타일).
- [ ] **Step 2: 실행해 컴파일 오류로 실패하는 것을 확인한다.** Run: `cargo test file_ -- --nocapture` Expected: 심볼 없음.
- [ ] **Step 3: 위 시그니처대로 추가한다.**
- [ ] **Step 4: Run** `cargo test` Expected: PASS(기존 포함).
- [ ] **Step 5: Commit** — `git commit -am "Add file transfer constants and IPC messages"`

---

### Task 3: 받기 쪽 — 이름 정리와 디스크 수신

**Files:**
- Create: `src/xfile.rs` (`mod xfile;`을 `src/main.rs`에 추가)
- Modify: `src/blob.rs`
- Test: 두 파일의 `tests`

**Interfaces:**
- Produces (`xfile.rs`):
  - `pub fn sanitize_name(name: &str) -> String` — 경로 구분자(`/`, `\`)와 그 앞의 모든 것을 버리고 마지막 요소만 쓴다. 제어 문자와 `<>:"|?*`를 `_`로 바꾼다. 끝의 점·공백을 제거한다. Windows 예약 이름(`CON PRN AUX NUL COM1-9 LPT1-9`, 확장자 앞 부분이 일치하면 대소문자 무시)은 앞에 `_`를 붙인다. 바이트 길이 120(문자 경계) 이하로 자르되 확장자는 보존한다. 결과가 비면 `"file"`. `..`·`.`은 `"file"`.
  - `pub fn receive_dir() -> PathBuf` — 다운로드 폴더(`$HOME/Downloads` 또는 `%USERPROFILE%\Downloads`가 디렉터리면 그것, 아니면 홈 폴더, 그것도 없으면 `std::env::temp_dir()`).
  - `pub fn claim_final(dir: &Path, name: &str) -> io::Result<PathBuf>` — `name`, `이름 (1).확장자`, `(2)`… 순으로 `OpenOptions::create_new`로 빈 파일을 만들어 이름을 선점하고 경로를 돌려준다(최대 1000회 후 오류).
  - `pub fn temp_path(dir: &Path, id: u32) -> PathBuf` — `dir/.localkvm-<id>.lkvm-part`.
  - `pub fn clean_stale(dir: &Path)` — `dir` 직속의 `.localkvm-*.lkvm-part`만 지운다.
- Produces (`blob.rs`):
  - `BlobReceiver::new(max_len: u64, file_dir: Option<PathBuf>)` — 호출부(`clipboard.rs`)는 `None`을 넘긴다. `Some`이면 `BlobKind::File`을 받는다(상한은 `max_len`과 같은 값으로 `MAX_FILE`를 넘긴다). `None`이면 지금처럼 File을 거절한다.
  - `Completed`는 `enum Completed { Bytes { kind: BlobKind, data: Vec<u8> }, File { name: String, path: PathBuf, len: u64 } }`가 되고, 이미지 쪽 호출부를 맞춘다.
  - `BlobReceiver::progress(&self) -> Option<(u32, String, u64, u64)>` — 진행 중 파일의 `(id, name, received, total)`.
  - 파일 수신: `on_start`에서 `temp_path`를 `create_new`로 열고(실패하면 `Cancel`), `on_chunk`는 데이터를 그 파일에 쓴다(메모리에는 쌓지 않는다. 쓰기 오류는 임시 파일을 지우고 `Cancel`), `on_end`에서 합이 `len`과 같으면 `claim_final(dir, sanitize_name(name))` 후 `rename(temp, final)`; 다르면 임시 파일 삭제 후 `Cancel`. `on_cancel`·`check_stall`·`reset`·`Cancel` 경로는 모두 임시 파일을 지운다.
- Consumes: `protocol::MAX_FILE`.

- [ ] **Step 1: 실패하는 테스트(`xfile.rs`).** `sanitize_name` 케이스: `"../../x"`→`"x"`, `"C:\\a\\b.txt"`→`"b.txt"`, `"CON"`→`"_CON"`, `"con.txt"`→`"_con.txt"`, `"a. "`→`"a"`, `""`→`"file"`, `".."`→`"file"`, 제어 문자 포함, 200자 이름이 120바이트 이하이고 확장자 `.pdf`를 보존, 한글 이름이 문자 경계에서 잘림. `claim_final`: 같은 이름을 세 번 요청하면 `a.pdf`, `a (1).pdf`, `a (2).pdf`이고 모두 실제로 생성됨(테스트마다 `std::env::temp_dir().join(format!("lkvm-xfile-{name}-{}", std::process::id()))` 디렉터리를 만들고 끝에 지운다). `clean_stale`: 패턴이 맞는 파일만 지우고 `notes.txt`는 남김.
- [ ] **Step 2: 실패하는 테스트(`blob.rs`).** `file_receive_writes_to_disk_and_renames_on_end`(작은 파일을 조각으로 넣고 `Done(File)`의 경로 내용이 같고 임시 파일은 없음), `file_receive_unsafe_name_stays_in_dir`(`"../evil"`이어도 `Done.path`의 부모가 `file_dir`), `file_receive_over_len_cancels_and_removes_temp`, `file_receive_short_end_cancels_and_removes_temp`, `file_receive_cancel_and_stall_and_reset_remove_temp`, `file_receive_rejects_over_max_and_second_start`, `receiver_without_file_dir_still_refuses_files`(기존 테스트 유지).
- [ ] **Step 3: 실행해 실패하는 것을 확인한다.** Run: `cargo test xfile blob -- --nocapture` Expected: FAIL(심볼 없음).
- [ ] **Step 4: 구현한다.** 이미지 경로의 동작은 바꾸지 않는다(기존 이미지 테스트가 그대로 통과해야 한다).
- [ ] **Step 5: Run** `cargo test` Expected: PASS.
- [ ] **Step 6: Commit** — `git add -A && git commit -m "Receive files on disk: safe names, temp file, rename on end"`

---

### Task 4: 보내기 쪽 — 파일 읽기 소스

**Files:**
- Modify: `src/blob.rs`
- Test: `blob.rs`의 `tests`

**Interfaces:**
- Produces:
  - `pub enum Source { Bytes(Vec<u8>), File(std::fs::File, u64) }` — `File`의 `u64`는 시작 때 잰 길이.
  - `pub fn spawn_send(id: u32, kind: BlobKind, src: Source, link: Sender<Msg>) -> SendHandle` (기존 `Vec<u8>` 인자를 `Source`로 바꾸고 `clipboard.rs` 호출부는 `Source::Bytes(png)`로 맞춘다).
  - `SendHandle::sent(&self) -> u64` — 지금까지 내보낸 바이트(진행 표시용, `Arc<AtomicU64>`).
  - `SendHandle::failure(&self) -> Option<&'static str>`는 두지 않는다: 실패 원인은 Task 5가 `completed()`와 취소 사건으로 판단한다. 단 파일이 줄어 읽기가 짧아지면 `BlobCancel`을 보내고 끝난다(`completed()`는 거짓).
- 조각은 `File`에서 `read_exact`로 `BLOB_CHUNK`씩 읽는다(마지막 조각은 남은 만큼). 읽기 오류나 예상보다 짧으면 `BlobCancel` 후 종료.

- [ ] **Step 1: 실패하는 테스트.** `file_source_sends_the_same_bytes_as_memory`(임시 파일의 내용을 조각으로 받아 이어 붙이면 원본과 같고 `BlobStart.len`이 파일 길이), `file_source_respects_window`(10조각 파일에서 확인 없이 `BLOB_WINDOW_CHUNKS`개만 나감), `file_source_that_shrinks_cancels`(`Source::File(f, len)`에 실제보다 큰 `len`을 주면 `BlobCancel`이 나가고 `completed()`는 거짓), `sent_counts_bytes`.
- [ ] **Step 2: 실행해 실패하는 것을 확인한다.** Run: `cargo test file_source sent_counts` Expected: FAIL.
- [ ] **Step 3: 구현한다.** 이미지 경로와 기존 sender 테스트는 `Source::Bytes`로 바꿔 그대로 통과시킨다.
- [ ] **Step 4: Run** `cargo test` Expected: PASS.
- [ ] **Step 5: Commit** — `git commit -am "Send files by reading them chunk by chunk"`

---

### Task 5: 파일 워커와 엔진 연결

**Files:**
- Create: `src/filexfer.rs` (`mod filexfer;`을 `src/main.rs`에 추가)
- Modify: `src/peer.rs`, `src/conn.rs`, `src/clipboard.rs`(id 비트 처리), `src/main.rs`
- Test: `filexfer.rs`, `conn.rs`의 `tests`

**Interfaces:**
- Produces (`filexfer.rs`):
  - `#[derive(Clone)] pub struct FileSync { .. }`
  - `FileSync::new(events: Sender<Event>) -> FileSync` — 워커 스레드를 시작하고 시작 시 `xfile::clean_stale(xfile::receive_dir())`를 부른다.
  - `FileSync::send(&self, path: PathBuf, link: Option<Sender<Msg>>)` — `link`가 `None`(연결 없음)이면 `Failed{"not_connected"}`.
  - `FileSync::blob_msg(&self, m: Msg, reply: Sender<Msg>)` — 일시 중지 여부는 호출자(`peer.rs`)가 이미 걸러 준다.
  - `FileSync::abort(&self)` — 진행 중인 보내기·받기를 모두 취소하고 임시 파일을 지운다(`"cancelled"`로 알린다).
  - 내부: 송신은 `next_id` 카운터에 `FILE_ID_BIT`를 붙인 id를 쓴다. 보내기 시작 전 검사 — 이미 보내는 중이면 `Failed{"busy"}`, 메타데이터를 못 읽거나 일반 파일이 아니면 `"unreadable"`, 길이가 `MAX_FILE`를 넘으면 `"too_large"`. 이름은 경로의 마지막 요소(`file_name()`)를 `BlobKind::File { name }`에 싣는다.
  - 진행 이벤트: 송신은 `SendHandle::sent()`, 수신은 `BlobReceiver::progress()`를 워커의 1초 주기 `recv_timeout` 틱에서(그리고 수신은 `Ack` 때마다 가능) **250ms 이상 간격으로** `Event::File{Progress}`로 내보낸다. 끝나면 정확히 한 번 `Done`(수신은 `path: Some`) 또는 `Failed`. 보낸 쪽의 완료는 `SendHandle::completed()`로, 상대의 `BlobCancel`을 받으면 `Failed{"cancelled"}`, 확인 대기 초과로 끝나면 `Failed{"timeout"}`, 수신 디스크 오류로 받은 쪽이 취소하면 보낸 쪽은 `"cancelled"`, 받은 쪽은 `"disk"`.
- Produces (`conn.rs`): `EngineLink::send_file(&self, _path: String) {}` (기본 빈 구현)과 `Command::SendFile { path }` 분기(`self.engine.send_file(path)`). 테스트용 가짜 엔진에 기록 필드를 추가한다.
- Produces (`peer.rs`): `Peer`에 `files: FileSync` 필드, `PeerLink::send_file`이 현재 연결의 `link`로 `files.send`를 부른다. `on_msg`의 라우팅:
  - `BlobStart { kind: File, .. }` → 일시 중지면 `BlobCancel` 회신(이미 있는 `!sharing` 분기가 File에도 적용됨), 아니면 `files.blob_msg`.
  - `BlobStart { kind: ClipboardImage }` → 기존대로 `clip.blob_msg`(일시 중지 분기 유지).
  - `BlobChunk/BlobEnd/BlobAck/BlobCancel` → `is_file_id(id)`이면 `files.blob_msg`, 아니면 `clip.blob_msg`.
  - `set_sharing(false)`와 `disconnect()`에서 `files.abort()`도 부른다. `connected()`에서는 `files.abort()`로 남은 전송을 정리한다.
- Consumes: Task 2–4의 심볼. `clipboard.rs`의 이미지 `next_id`는 `FILE_ID_BIT`가 서지 않게 `& !FILE_ID_BIT`로 제한하고, `BlobReceiver::new(MAX_IMAGE_PNG as u64, None)`을 쓴다.

- [ ] **Step 1: 실패하는 테스트(`filexfer.rs`).** 워커 로직은 채널만으로 시험 가능하게 `FileSync::new_with(events, dir: PathBuf)`(테스트용 수신 폴더)를 둔다. 임시 폴더에서:
  - `send_to_missing_file_fails_unreadable`, `send_over_limit_fails_too_large`(스파스 파일로 `set_len(MAX_FILE+1)`), `send_without_link_fails_not_connected`, `second_send_while_sending_fails_busy`.
  - `two_workers_transfer_a_file_end_to_end` — 두 `FileSync`를 채널로 이어(한쪽의 `link`가 다른 쪽의 `blob_msg`로 가고 그 `reply`가 되돌아가게) 40조각쯤의 파일을 보내고, 받은 파일의 내용이 같으며 양쪽이 `Done`을 한 번씩 내고 임시 파일이 없음을 확인.
  - `receiver_disk_error_reports_disk_and_cancels_sender`(수신 폴더를 지워서 실패시킴), `abort_removes_temp_and_reports_cancelled`.
- [ ] **Step 2: 실패하는 테스트(`conn.rs`).** `send_file_command_reaches_the_engine` — `Command::SendFile{path:"/x"}`가 가짜 엔진에 `"/x"`로 전달됨(기존 `SetSharing` 테스트 방식).
- [ ] **Step 3: 실패하는 테스트(`peer.rs` 라우팅).** 라우팅 판단을 `fn route(m: &Msg) -> Route`(`Route::{Image, File, Other}`) 순수 함수로 빼서 시험한다: 파일 id의 `Chunk/End/Ack/Cancel`은 `File`, 이미지 id는 `Image`, `BlobStart{File}`은 `File`, `BlobStart{ClipboardImage}`는 `Image`. 이미지와 파일이 동시에 오가도 서로의 메시지를 건드리지 않는다는 근거가 된다.
- [ ] **Step 4: 실행해 실패하는 것을 확인한다.** Run: `cargo test filexfer route send_file_command` Expected: FAIL.
- [ ] **Step 5: 구현한다.**
- [ ] **Step 6: Run** `cargo test && cargo clippy --all-targets -- -D warnings` Expected: PASS, 경고 없음.
- [ ] **Step 7: Commit** — `git add -A && git commit -m "Send and receive files in the engine (own worker, file id bit)"`

---

### Task 6: GUI — 메뉴, 진행 표시, 파일 선택

**Files:**
- Modify: `src/gui/model.rs`, `src/gui/tray.rs`, `src/gui/mod.rs`, `src/gui/i18n.rs`, `src/gui/sys.rs`
- Test: `model.rs`, `tray.rs`의 `tests`

**Interfaces:**
- Produces (`model.rs`):
  - `pub struct FileStatus { pub dir: FileDir, pub name: String, pub state: FileState, pub at: Instant }`
  - `Model.file: Option<FileStatus>`; `Model.last_received: Option<PathBuf>`.
  - `Event::File`를 받으면 `file`을 갱신하고, `Done{path: Some}`이면 `last_received`도 갱신하며 로그에 한 줄 남긴다(`Failed`도 한 줄).
  - `Model::file_line(&self, lang: Lang, now: Instant) -> Option<String>` — `Progress`는 항상, `Done/Failed`는 마지막 갱신 후 10초까지, 그 뒤 `None`. 문구는 예: `"받는 중 문서.pdf · 42%"`, `"보내는 중 …"`, `"받음: 문서.pdf"`, `"보내지 못함: 파일이 너무 큽니다 (최대 256MB)"`.
  - `Model::can_send_file(&self) -> bool` — 상대와 연결된 상태(`Connected|Forwarding|Controlled`)이고 일시 중지가 아니며 보내는 파일 전송이 진행 중이 아님.
  - 엔진이 멈추거나 연결 상태가 바뀌면(`EngineExited`, `Status`가 연결 상태를 벗어남) 진행 중이던 `Progress` 표시를 지운다.
- Produces (`tray.rs`): `TrayItem::SendFile`(활성은 `can_send_file`일 때만, 아니면 비활성으로 표시), `TrayItem::Transfer(String)`(비활성 둘째 줄, `file_line`이 있을 때만 헤더 바로 아래), `TrayItem::ShowReceived`(`last_received`가 있을 때 메뉴에 표시). ID 상수 `ID_SEND_FILE`, `ID_SHOW_RECEIVED`.
- Produces (`i18n.rs`): `MenuSendFile`("파일 보내기…" / "Send file…"), `MenuShowReceived`("받은 파일 보기" / "Show received file"), `FileSending`, `FileReceiving`, `FileReceived`, `FileSent`, 실패 사유별 문구(`FileFailBusy/TooLarge/Unreadable/NotConnected/Paused/Cancelled/Disk/Timeout`). 기존 i18n 테스트(모든 언어에 문구가 있는지)를 그대로 통과시킨다.
- Produces (`sys.rs`): `pub fn reveal_in_file_manager(path: &Path)` — macOS `open -R <path>`, Windows `explorer /select,<path>`(경로는 인자로 따로 넘기고 셸을 거치지 않는다. 가능하면 기존 `open_url` 스타일의 `Command` 사용).
- `mod.rs`의 `handle_tray`: `TrayItem::SendFile` → 메인 스레드에서 `rfd::FileDialog::new().pick_file()`(블로킹, 취소하면 `None`) → 선택되면 `Command::SendFile { path }`를 엔진에 보낸다(기존 명령 전송 경로 사용). `TrayItem::ShowReceived` → `sys::reveal_in_file_manager`.

- [ ] **Step 1: 실패하는 테스트(`model.rs`).** `file_events_update_the_status_and_clear_on_disconnect`, `file_line_shows_progress_percent_and_expires_after_ten_seconds`(주입한 `Instant`로), `can_send_file_needs_connection_no_pause_and_nothing_sending`, `received_file_is_remembered_for_the_tray`.
- [ ] **Step 2: 실패하는 테스트(`tray.rs`).** `tray_offers_send_file_only_when_it_can_send`, `tray_shows_transfer_line_and_show_received`, 기존 트레이 테스트가 새 필드로 깨지지 않게 갱신.
- [ ] **Step 3: 실행해 실패하는 것을 확인한다.** Run: `cargo test file_ tray_` Expected: FAIL.
- [ ] **Step 4: 구현한다.** 퍼센트는 `total == 0`일 때 0으로 처리한다(0바이트 파일).
- [ ] **Step 5: Run** `cargo test && cargo clippy --all-targets -- -D warnings && cargo fmt --check` Expected: PASS.
- [ ] **Step 6: Commit** — `git add -A && git commit -m "Add Send file to the tray with a progress line"`

---

### Task 7: 문서와 점검

**Files:**
- Modify: `README.md`, `README.ko.md`, `docs/superpowers/specs/2026-12-12-image-clipboard-and-file-transfer-design.md`(구현 결과 반영이 필요하면)

- [ ] **Step 1:** README 두 곳에 "파일 보내기"(트레이 메뉴, 다운로드 폴더에 저장, 확인 창 없음, 최대 256 MB, 한 번에 한 파일)를 짧게 추가한다.
- [ ] **Step 2: 전체 점검.** Run: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test && cargo deny --all-features check` Expected: 모두 통과.
- [ ] **Step 3: 실기기 점검 목록을 PR 본문에 "Not verified"로 적는다**(Mac↔Windows 두 방향 전송, 큰 파일 중 키 입력이 끊기지 않는지, 파일 선택 창이 메인 스레드에서 열리는지(macOS), 일시 중지·케이블 분리 중 취소, 같은 이름 번호 붙이기).
- [ ] **Step 4: Commit** — `git commit -am "Document file sending"`

# 이미지 클립보드 공유 (1단계) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 한쪽에서 복사한 스크린샷(이미지 클립보드)이 제어권이 넘어갈 때 다른 쪽 클립보드로 건너간다. 입력은 전송 중에도 거의 지연되지 않는다.

**Architecture:** 암호화된 기존 TCP 채널 위에 조각 전송 계층(`BlobStart/Chunk/Ack/End/Cancel`, 프로토콜 v7)을 얹는다. 보내는 쪽은 미응답 조각을 4개(128KB)로 제한해 입력이 끼어들 틈을 만든다. 상태 머신은 순수 함수에 가깝게 만들어(`blob.rs`) 클립보드 워커(`clipboard.rs`)가 호출한다. 이미지는 PNG로 압축해 보낸다.

**Tech Stack:** Rust, postcard, arboard(`image-data`), `png` 0.18(이미 `Cargo.lock`에 있음), `sha2`(이미 사용 중).

**Spec:** `docs/superpowers/specs/2026-12-12-image-clipboard-and-file-transfer-design.md`

## Global Constraints

- 프로토콜 `VERSION`을 6에서 7로 올린다. mDNS의 `TXT_VERSION`(`src/discovery.rs`)도 `"7"`로 맞춘다. 릴리스는 0.5.0이며 이 계획에서는 버전 올림 PR을 만들지 않는다.
- `BlobKind::File { name: String }`은 v7 와이어 형식에 포함하되, 1단계 수신 측은 `File` 시작을 `BlobCancel`로 거절한다.
- 상수(모두 `protocol.rs`): 조각 `BLOB_CHUNK = 32 * 1024`, 미응답 상한 `BLOB_WINDOW_CHUNKS = 4`, 응답 주기 `BLOB_ACK_EVERY = 2`(조각), 이미지 PNG 상한 `MAX_IMAGE_PNG = 16 * 1024 * 1024`, 디코드 픽셀 상한 `MAX_IMAGE_PIXELS = 64_000_000`, 수신 정체 `BLOB_STALL = 15초`, 송신 응답 대기 `BLOB_ACK_TIMEOUT = 10초`.
- 텍스트가 비어 있지 않으면 텍스트(`Msg::Clipboard`)만 보낸다. 이미지는 텍스트가 비어 있고 이미지가 있을 때만 보낸다.
- 클립보드 공유가 꺼져 있거나 일시 중지이면 보내지도 받지도 않는다. 받는 쪽은 `BlobStart`를 `BlobCancel`로 거절한다.
- PNG 디코드가 성공한 뒤에만 클립보드를 바꾼다. 실패하면 로그만 남기고 기존 클립보드를 그대로 둔다.
- 방향당 동시 전송은 한 건. 입력 훅 스레드에서는 클립보드/PNG 작업을 하지 않는다(기존처럼 워커 스레드에서만).
- Windows MSVC 정적 CRT 빌드(`.cargo/config.toml`)와 `cargo deny`(라이선스 허용 목록)를 깨지 않는다.
- 커밋 메시지와 PR 본문에 Co-Authored-By 같은 Claude 표기를 넣지 않는다.

## Review Focus

1. 선언한 `len`보다 많은 바이트가 오는 전송(조각 합이 `len` 초과): 즉시 취소하고 메모리를 비운다. (Task 2)
2. 이미 취소됐거나 모르는 `id`의 `BlobChunk`/`BlobEnd`: 무시하고 죽지 않는다. (Task 2)
3. 헤더가 거대한 크기를 주장하는 PNG(디코드 폭탄): 픽셀 상한을 넘으면 메모리를 할당하기 전에 거절한다. (Task 4)
4. 전송 중 연결이 끊기거나(`Reset`) 공유 토글이 꺼짐: 받는 쪽의 반쪽 데이터와 보내는 쪽 스레드가 정리된다. (Task 2, 3, 5)
5. 클립보드에 텍스트와 이미지가 함께 있거나 이미지가 상한을 넘는 경우: 텍스트만 보내거나 로그만 남기고 보내지 않는다. (Task 5)

---

### Task 1: 프로토콜 v7 메시지와 상수

**Files:**
- Modify: `src/protocol.rs` (상수, `BlobKind`, `Msg` 변형, 테스트)
- Modify: `src/discovery.rs:12,318` (`TXT_VERSION` 및 그 테스트의 `"6"`)
- Modify: `src/peer.rs:312` 부근 `on_msg` (새 변형을 일단 무시하는 팔 추가)

**Interfaces:**
- Produces (모두 `crate::protocol`):
  - `pub const BLOB_CHUNK: usize`, `BLOB_WINDOW_CHUNKS: usize`, `BLOB_ACK_EVERY: usize`, `MAX_IMAGE_PNG: usize`, `MAX_IMAGE_PIXELS: u64`, `BLOB_STALL: Duration`, `BLOB_ACK_TIMEOUT: Duration` (값은 Global Constraints)
  - `pub enum BlobKind { ClipboardImage, File { name: String } }` (`Serialize, Deserialize, Clone, Debug, PartialEq`)
  - `Msg::BlobStart { id: u32, kind: BlobKind, len: u64 }`, `Msg::BlobChunk { id: u32, data: Vec<u8> }`, `Msg::BlobAck { id: u32, received: u64 }`, `Msg::BlobEnd { id: u32 }`, `Msg::BlobCancel { id: u32 }`. **`Msg` 열거형의 맨 끝에 추가**한다(postcard는 변형 순서로 부호화하므로 기존 변형의 번호를 바꾸지 않는다).

- [ ] **Step 1: 실패하는 테스트를 쓴다** — `protocol.rs`의 `msg_roundtrip`의 `msgs` 배열에 다섯 변형을 추가한다: `BlobStart { id: 7, kind: BlobKind::ClipboardImage, len: 123_456 }`, `BlobStart { id: 8, kind: BlobKind::File { name: "문서.pdf".into() }, len: 1 }`, `BlobChunk { id: 7, data: vec![1; BLOB_CHUNK] }`, `BlobAck { id: 7, received: 65_536 }`, `BlobEnd { id: 7 }`, `BlobCancel { id: 7 }`. 새 테스트 `blob_chunk_fits_in_a_frame`: `BlobChunk`를 `BLOB_CHUNK` 바이트로 직렬화한 길이가 `MAX_FRAME`보다 훨씬 작음(`< 64 * 1024`)을 단언한다. 새 테스트 `blob_variants_are_appended`: `postcard::to_stdvec(&Msg::Unpair)`의 첫 바이트가 변경 전 값과 같음을 단언한다(현재 값은 구현 전에 `cargo test`로 한 번 찍어 상수로 박는다).

- [ ] **Step 2: 실행해서 실패를 확인한다**

Run: `cargo test protocol:: 2>&1 | tail -20`
Expected: FAIL (`BlobKind`/`Msg::Blob*` 미정의로 컴파일 오류)

- [ ] **Step 3: 구현한다** — `protocol.rs`에 위 상수·`BlobKind`·`Msg` 변형을 추가하고 `VERSION`을 7로 올린다. `peer.rs`의 `on_msg`에 `Msg::BlobStart { .. } | Msg::BlobChunk { .. } | Msg::BlobAck { .. } | Msg::BlobEnd { .. } | Msg::BlobCancel { .. } => {}` 팔을 추가한다(Task 5에서 교체된다는 주석 한 줄). `discovery.rs`의 `TXT_VERSION`과 테스트의 `("v", "6")`을 `"7"`로 바꾼다.

- [ ] **Step 4: 통과를 확인한다**

Run: `cargo test 2>&1 | tail -5`
Expected: 모든 테스트 PASS (`conn.rs`/`discovery.rs`의 버전 관련 테스트 포함), `cargo clippy --all-targets -- -D warnings`와 `cargo fmt --check` 깨끗

- [ ] **Step 5: 커밋**

```bash
git add src/protocol.rs src/discovery.rs src/peer.rs
git commit -m "Add blob transfer messages and bump the protocol to v7"
```

---

### Task 2: 수신 상태 머신 `BlobReceiver`

**Files:**
- Create: `src/blob.rs` (이 Task에서 수신부, Task 3에서 송신부를 같은 파일에 추가)
- Modify: `src/main.rs` (`mod blob;` 추가, 알파벳 순서 위치)
- Test: `src/blob.rs`의 `#[cfg(test)] mod tests`

**Interfaces:**
- Consumes: Task 1의 상수와 `BlobKind`.
- Produces (`crate::blob`):
  - `pub struct Completed { pub kind: BlobKind, pub data: Vec<u8> }`
  - `pub enum RecvOutcome { None, Ack(u64), Done(Completed), Cancel }` — `Ack(n)`: 보내야 할 누적 바이트, `Cancel`: 호출자가 `Msg::BlobCancel { id }`를 보내야 함(수신 측 상태는 이미 비워짐).
  - `pub struct BlobReceiver` 와 `BlobReceiver::new(max_len: u64)`, `fn on_start(&mut self, id: u32, kind: BlobKind, len: u64, now: Instant) -> RecvOutcome`, `fn on_chunk(&mut self, id: u32, data: &[u8], now: Instant) -> RecvOutcome`, `fn on_end(&mut self, id: u32) -> RecvOutcome`, `fn on_cancel(&mut self, id: u32)`, `fn check_stall(&mut self, now: Instant) -> Option<u32>`(정체로 비웠으면 그 `id`), `fn reset(&mut self)`, `fn active_id(&self) -> Option<u32>`.

규칙(테스트가 정한다): `File` 종류, `len > max_len`, 이미 진행 중인 전송이 있을 때의 새 `on_start`는 `Cancel`. 조각 합이 `len`을 넘으면 `Cancel`하고 비운다. `on_end`는 받은 바이트가 정확히 `len`일 때만 `Done`, 아니면 `Cancel`. `BLOB_ACK_EVERY` 조각마다 `Ack(받은 누적 바이트)`. 모르는 `id`의 `on_chunk`/`on_end`/`on_cancel`은 `None`(무시, 상태 불변).

- [ ] **Step 1: 실패하는 테스트를 쓴다** — 테스트 이름과 단언:
  - `receiver_assembles_and_acks`: `len = 5 * BLOB_CHUNK`인 `ClipboardImage` 시작 후 조각을 하나씩 넣으면, 2번째와 4번째 조각에서만 `Ack(2*BLOB_CHUNK as u64)`, `Ack(4*...)`가 나오고 나머지는 `None`; 5번째 후 `on_end`가 `Done`이며 `data.len() == 5 * BLOB_CHUNK`.
  - `receiver_rejects_file_oversize_and_overlap`: `File` 시작은 `Cancel`; `len = max+1`은 `Cancel`; 진행 중에 다른 `id`로 `on_start`하면 `Cancel`(원래 전송은 계속 유효해야 함을 `active_id()`로 단언).
  - `receiver_cancels_on_overrun`: `len = 10`에 조각 6바이트 두 개를 넣으면 두 번째에서 `Cancel`, 이후 `active_id() == None`.
  - `receiver_ignores_unknown_ids`: 전송이 없을 때, 또는 다른 `id`로 `on_chunk`/`on_end`/`on_cancel`을 불러도 `None`이고 진행 중 전송이 그대로다.
  - `receiver_short_end_cancels`: 받은 바이트가 `len`보다 적을 때 `on_end`는 `Cancel`.
  - `receiver_stalls_and_resets`: `check_stall(start + BLOB_STALL + 1s)`는 `Some(id)`이고 이후 `active_id() == None`; `reset()`도 같은 결과.

- [ ] **Step 2: 실패를 확인한다**

Run: `cargo test blob:: 2>&1 | tail -15`
Expected: FAIL (`blob` 모듈/타입 없음)

- [ ] **Step 3: 구현한다** — 위 시그니처대로 `BlobReceiver`를 구현한다. 내부 상태는 진행 중 전송 하나(`id`, `kind`, `len`, `Vec<u8>`, 마지막 수신 시각, 마지막으로 응답한 조각 수)이다. 데이터 버퍼는 `len`을 믿고 미리 할당하지 말고(`max_len` 이하라도) `Vec::new()`로 시작해 들어오는 대로 늘린다.

- [ ] **Step 4: 통과를 확인한다**

Run: `cargo test blob:: 2>&1 | tail -10`
Expected: PASS 6개, clippy/fmt 깨끗

- [ ] **Step 5: 커밋**

```bash
git add src/blob.rs src/main.rs
git commit -m "Add BlobReceiver, the receiving state machine of chunked transfers"
```

---

### Task 3: 송신기 `spawn_send`

**Files:**
- Modify: `src/blob.rs`
- Test: `src/blob.rs` 테스트 모듈

**Interfaces:**
- Consumes: Task 1 상수·메시지.
- Produces (`crate::blob`):
  - `pub enum SendEvent { Ack(u64), Cancel }`
  - `pub struct SendHandle { /* 내부 Sender<SendEvent>, JoinHandle */ }` 와 `impl SendHandle { pub fn event(&self, e: SendEvent); pub fn is_finished(&self) -> bool }`
  - `pub fn spawn_send(id: u32, kind: BlobKind, data: Vec<u8>, link: Sender<Msg>) -> SendHandle` — 스레드 하나가 `BlobStart`, 조각들, `BlobEnd` 순으로 `link`에 넣는다. 보낸 누적 바이트에서 마지막 `Ack` 바이트를 뺀 값(미응답)이 `BLOB_WINDOW_CHUNKS * BLOB_CHUNK`에 닿으면 `SendEvent`를 기다린다. `Cancel`이 오거나 `BLOB_ACK_TIMEOUT` 동안 `Ack`가 없으면 `BlobCancel { id }`를 보내고 끝낸다. `link.send`가 실패하면(연결 종료) 조용히 끝낸다.

- [ ] **Step 1: 실패하는 테스트를 쓴다** — `link`는 `mpsc::channel::<Msg>()`로 만들고, 테스트가 수신기 역할을 한다.
  - `sender_respects_window`: `data = 10 * BLOB_CHUNK`로 시작하면, `Ack`를 주지 않은 채 `link`에서 꺼낼 수 있는 `BlobChunk`가 정확히 `BLOB_WINDOW_CHUNKS`개(그 뒤 150ms 동안 더 오지 않음)이고 첫 메시지는 `BlobStart { len }`이다.
  - `sender_completes_with_acks`: 받은 조각 수에 맞춰 `Ack(누적)`를 계속 주면 모든 조각 후 `BlobEnd { id }`가 오고, 이어 붙인 `data`가 원본과 같고 `is_finished()`가 된다.
  - `sender_cancel_event_sends_blobcancel`: 창이 찬 상태에서 `event(SendEvent::Cancel)` 후 `BlobCancel { id }`가 오고 스레드가 끝난다.
  - `sender_ack_timeout_cancels`: 타임아웃을 테스트에서 줄일 수 있도록 내부 함수 `fn run_send(.., ack_timeout: Duration)`을 두고 `spawn_send`가 `BLOB_ACK_TIMEOUT`을 넘기게 한다. 50ms 타임아웃에서 `Ack`가 없으면 `BlobCancel`이 온다.
  - `sender_stops_when_link_closed`: 수신기를 드롭하면 스레드가 끝난다(`is_finished()`를 짧게 폴링).

- [ ] **Step 2: 실패를 확인한다**

Run: `cargo test blob::tests::sender 2>&1 | tail -15`
Expected: FAIL (`spawn_send` 없음)

- [ ] **Step 3: 구현한다** — 이벤트는 `mpsc::channel`로 받고 `recv_timeout`으로 기다린다. 응답 대기는 창이 찰 때만 한다(창에 여유가 있으면 쌓인 이벤트를 `try_recv`로 비우기만 한다).

- [ ] **Step 4: 통과를 확인한다**

Run: `cargo test blob:: 2>&1 | tail -10`
Expected: PASS(수신 6 + 송신 5), clippy/fmt 깨끗

- [ ] **Step 5: 커밋**

```bash
git add src/blob.rs
git commit -m "Add spawn_send, the windowed sender of chunked transfers"
```

---

### Task 4: PNG 인코드/디코드 `clipimg`

**Files:**
- Create: `src/clipimg.rs`
- Modify: `src/main.rs` (`mod clipimg;`), `Cargo.toml`
- Test: `src/clipimg.rs` 테스트 모듈

**Interfaces:**
- Consumes: Task 1의 `MAX_IMAGE_PNG`, `MAX_IMAGE_PIXELS`.
- Produces (`crate::clipimg`):
  - `pub struct Rgba { pub width: usize, pub height: usize, pub bytes: Vec<u8> }` (`bytes.len() == width*height*4`)
  - `pub fn encode_png(img: &Rgba) -> Result<Vec<u8>, String>` — 결과가 `MAX_IMAGE_PNG`를 넘으면 `Err`.
  - `pub fn decode_png(png: &[u8]) -> Result<Rgba, String>` — PNG 헤더의 `width*height`가 `MAX_IMAGE_PIXELS`를 넘으면 **버퍼를 할당하기 전에** `Err`. 입력이 `MAX_IMAGE_PNG`를 넘어도 `Err`. 8비트 RGBA가 아닌 PNG(회색조, RGB, 16비트, 팔레트)도 RGBA 8비트로 변환해 반환한다.
  - `pub fn hash(img: &Rgba) -> [u8; 32]` — `sha2::Sha256`으로 `width`, `height`, `bytes`를 해시.
- `Cargo.toml`: `arboard`에 `features = ["image-data"]`를 켜고 `png = "0.18"`을 추가한다.

- [ ] **Step 1: 실패하는 테스트를 쓴다**
  - `png_roundtrip_is_lossless`: 3x2 RGBA(서로 다른 값, 알파 포함)를 인코드 후 디코드하면 `width`, `height`, `bytes`가 같다.
  - `decode_rejects_bomb_before_allocating`: 직접 만든 PNG 헤더(시그니처 + IHDR로 `width = 100_000`, `height = 100_000`, 8비트 RGBA, 이후 데이터 없음 — `png::Encoder`로 만들 수 없으므로 IHDR 청크 바이트와 CRC를 테스트 안에서 조립한다)를 넣으면 `Err`이고 `"pixels"`라는 낱말을 포함한다(메모리 할당 없이 즉시 반환됨을 테스트가 빠르게 끝나는 것으로 확인).
  - `decode_rejects_garbage_and_oversized_input`: `b"not a png"`는 `Err`, 길이가 `MAX_IMAGE_PNG + 1`인 바이트열도 `Err`.
  - `decode_converts_rgb_to_rgba`: `png::Encoder`로 만든 8비트 RGB PNG를 디코드하면 알파가 255인 RGBA가 나온다.
  - `hash_differs_for_different_pixels`: 한 픽셀만 다른 두 이미지의 해시가 다르고, 같은 이미지는 같다.

- [ ] **Step 2: 실패를 확인한다**

Run: `cargo test clipimg:: 2>&1 | tail -15`
Expected: FAIL (모듈 없음)

- [ ] **Step 3: 구현한다** — `png::Decoder`의 `read_info()` 결과(`info().width/height`)로 픽셀 수를 먼저 검사하고, 그다음 `output_buffer_size()`만큼만 할당한다. `decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16)`으로 8비트 변환 후, 색 종류에 맞춰 RGBA로 확장한다.

- [ ] **Step 4: 통과를 확인한다**

Run: `cargo test clipimg:: 2>&1 | tail -10 && cargo deny --all-features check licenses 2>&1 | tail -3`
Expected: PASS 5개, `licenses ok`(새로 켜진 `image-data` 의존성이 허용 목록을 통과하는지가 이 Task의 검증이다. 실패하면 `deny.toml`을 바꾸지 말고 어떤 크레이트의 어떤 라이선스인지 보고한다), clippy/fmt 깨끗

- [ ] **Step 5: 커밋**

```bash
git add src/clipimg.rs src/main.rs Cargo.toml Cargo.lock
git commit -m "Add PNG encode/decode for clipboard images with a pixel limit"
```

---

### Task 5: 클립보드 워커 연결과 UI 문구

**Files:**
- Modify: `src/clipboard.rs` (워커, `ClipSync`, `SyncState`)
- Modify: `src/peer.rs` (Task 1의 임시 팔을 교체, `connected()`/`disconnect()`와 `ClipSync` 연결)
- Modify: `src/gui/i18n.rs:164` (`MenuClipboard`)
- Test: `src/clipboard.rs` 테스트 모듈

**Interfaces:**
- Consumes: Task 1 메시지·상수, Task 2 `BlobReceiver`/`RecvOutcome`, Task 3 `spawn_send`/`SendHandle`/`SendEvent`, Task 4 `clipimg::{Rgba, encode_png, decode_png, hash}`.
- Produces:
  - `ClipSync::blob_msg(&self, m: Msg, reply: Sender<Msg>)` — `BlobStart/Chunk/Ack/End/Cancel`을 워커로 넘긴다(공유가 꺼져 있으면 `BlobStart`는 `BlobCancel`로 거절, 나머지는 무시).
  - `SyncState`에 이미지 부분: `fn outgoing_image(&mut self, h: [u8; 32]) -> bool`(이미 공유한 해시면 `false`, 아니면 기억하고 `true`)와 `fn received_image(&mut self, h: [u8; 32])`. 텍스트용 기존 메서드와 서로 간섭하지 않는다(텍스트를 보내면 이미지 해시를 지우고 그 반대도 같다).
  - 워커는 `recv_timeout(1s)`로 돌며 틈마다 `BlobReceiver::check_stall`을 호출해 정체된 전송이면 `BlobCancel`을 보낸다.

동작(테스트가 정한다): `Cmd::Push`는 `get_text()`가 비어 있지 않으면 지금처럼 텍스트만 보낸다. 텍스트가 비었거나 읽을 수 없고 `get_image()`가 성공하면 `encode_png` → 해시 확인 → `spawn_send(id, ClipboardImage, png, link)`. 송신이 진행 중이면(`SendHandle::is_finished()`가 `false`) 건너뛴다. `encode_png` 실패(상한 초과)는 `warn!` 로그만 남기고 보내지 않는다. 수신 `Done`이면 `decode_png` → 성공 시 `cb.set_image`, `received_image(hash)`; 실패하면 `warn!`만. `Reset`과 `set_enabled(false)`는 진행 중인 송신에 `SendEvent::Cancel`을 보내고 `BlobReceiver::reset()`한다.

- [ ] **Step 1: 실패하는 테스트를 쓴다** — OS 클립보드를 쓰지 않는 순수 로직만 테스트한다.
  - `image_dedup`: `SyncState::default()`에서 `outgoing_image(h)`는 `true`, 같은 `h`로 다시 부르면 `false`, 다른 `h2`는 `true`; `received_image(h3)` 후 `outgoing_image(h3)`는 `false`.
  - `text_and_image_dedup_do_not_interfere`: 텍스트를 `outgoing("a")`로 보낸 뒤에도 `outgoing_image(h)`는 `true`이고, 이미지를 보낸 뒤 같은 텍스트 `"a"`도 다시 `Some`이다(서로 상대를 무효화).
  - `disabled_sharing_rejects_blob_start`: `ClipSync::new(false)`에 `blob_msg(BlobStart { id: 3, kind: ClipboardImage, len: 10 }, reply)`를 주면 `reply`로 `Msg::BlobCancel { id: 3 }`가 온다(워커 스레드를 쓰지 않고 `blob_msg`가 호출 스레드에서 거절하므로 OS 클립보드 없이 결정적으로 테스트된다).
  - `blob_msg_routes_when_enabled`: 이 동작은 `handle_blob(state, msg, reply, cb_apply)` 같은 순수 함수로 분리해 `BlobReceiver`와 `Msg`만으로 테스트한다. 조각을 순서대로 넣어 `Done`이 나오면 `apply` 콜백에 PNG 바이트가 전달됨을 단언하고, 콜백이 실패(`Err`)를 돌려줘도 패닉하지 않고 `received_image`가 호출되지 않음을 단언한다.

- [ ] **Step 2: 실패를 확인한다**

Run: `cargo test clipboard:: 2>&1 | tail -15`
Expected: FAIL (새 메서드·타입 없음)

- [ ] **Step 3: 구현한다** — 위 동작대로 `clipboard.rs`를 확장한다. `peer.rs`의 `on_msg`에서 `Msg::BlobStart/Chunk/Ack/End/Cancel`을 `self.clip.blob_msg(m, <link의 tcp Sender 복사본>)`로 보낸다(링크가 없으면 무시. `link`는 `self.hook.lock().unwrap().link`에서 `tcp.clone()`). `self.sharing`이 `false`(일시 중지)이면 `BlobStart`는 `blob_msg`로 넘기지 않고 곧바로 `BlobCancel { id }`로 거절하며, 나머지 `Blob*`는 무시한다. `i18n.rs`의 `MenuClipboard`를 `("클립보드 공유 (텍스트·이미지)", "Share clipboard (text, images)")`로 바꾼다. 모듈 머리 주석도 "plain text"에서 텍스트와 이미지로 고친다.

- [ ] **Step 4: 통과를 확인한다**

Run: `cargo test 2>&1 | tail -5 && cargo clippy --all-targets -- -D warnings 2>&1 | tail -3 && cargo fmt --check`
Expected: 모든 테스트 PASS, 경고 없음

- [ ] **Step 5: 수동 확인(Mac 한 대에서 가능한 범위)** — `cargo run --release`로 앱을 켜고, 스크린샷을 클립보드로 복사한 뒤 로그에서 `clipboard: image ...` 송신 시도 로그가 나오는지(연결된 상대가 없으면 보내지 않음) 확인한다. 두 컴퓨터 사이의 실제 전송은 사용자가 확인해야 하므로 PR 본문에 "실기기 미확인"이라고 적는다.

- [ ] **Step 6: 커밋**

```bash
git add src/clipboard.rs src/peer.rs src/gui/i18n.rs
git commit -m "Share image clipboard over chunked blob transfers"
```

---

### Task 6: 문서

**Files:**
- Modify: `README.md`, `README.ko.md` (프로토콜 절의 v6 → v7, 업데이트 안내 문구, 클립보드 설명에 이미지, 새 메시지 표가 있으면 추가)

- [ ] **Step 1:** `README.md:60`/`README.ko.md:59`의 "v6는 v5와 통신하지 않습니다" 문단 바로 위에 "v7은 v6과 통신하지 않습니다. 양쪽을 같은 버전으로 업데이트하세요." 항목을 추가하고, 두 README의 `Protocol (v6)` / `프로토콜 (v6)` 제목을 v7로 바꾸고 `Blob*` 메시지 다섯 개를 설명한다(한 줄씩). 클립보드 기능을 설명하는 곳에는 "텍스트와 이미지(스크린샷)가 제어권을 따라 건너간다. 이미지는 PNG 16MB까지"를 쓴다.
- [ ] **Step 2: 확인** — Run: `grep -n "v6\|Protocol\|프로토콜" README.md README.ko.md` 출력에서 현재 프로토콜을 가리키는 곳에 `v6`가 남지 않았는지 확인한다(과거 호환을 설명하는 문장은 남겨도 된다).
- [ ] **Step 3: 커밋**

```bash
git add README.md README.ko.md
git commit -m "Document protocol v7 and image clipboard sharing"
```

---

## 완료 기준
- `cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`, `cargo deny --all-features check`가 모두 통과한다.
- CI의 7개 체크가 통과한다(특히 `Windows installer`와 `cargo-deny`).
- PR 본문에 실기기 미확인과 "0.5.0으로 별도 릴리스 필요(양쪽 모두 업데이트)"를 적는다.

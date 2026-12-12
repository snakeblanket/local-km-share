# 서식 있는 클립보드 (HTML / RTF) 구현 계획

> **에이전트 작업자에게:** 필수 하위 스킬: superpowers:executing-plans(또는 subagent-driven-development)로 task 단위로 구현한다. 단계는 체크박스(`- [ ]`)로 추적한다.

**목표:** 복사한 항목의 HTML과 RTF를 일반 텍스트와 함께 반대편 컴퓨터로 옮겨 서식을 유지한다(프로토콜 v8, 릴리스 0.6.0).

**구조:** 새 메시지 `Msg::ClipboardRich { items }`(형식 이름 + 바이트 목록)를 한 TCP 메시지로 보낸다. 묶음 만들기·상한·비교는 OS와 무관한 순수 코드(`clipbundle.rs`)로 두고, 클립보드 읽기/쓰기는 작은 trait(`ClipIo`) 뒤에 둔다. HTML은 arboard, RTF만 OS 직접(Windows: `clipboard-win`, macOS: `objc2-app-kit`).

**기술:** Rust, postcard, arboard 3.7(이미 사용), `clipboard-win` 5.5와 `objc2`/`objc2-app-kit`/`objc2-foundation`(모두 arboard가 이미 끌어오는 크레이트라 새 크레이트는 없고, 직접 의존성으로만 추가한다).

**설계:** `docs/superpowers/specs/2026-12-13-rich-clipboard-design.md` (승인됨, 2026-12-13). 이 계획은 설계에서 논증한다. 충돌하면 설계가 우선이다.

## 전역 제약

- 프로토콜 `VERSION` 7 → 8. `Msg::ClipboardRich`는 **`Msg` enum의 맨 끝**(`BlobCancel` 다음)에 추가한다. 기존 변형 번호를 바꾸지 않는다.
- 형식 이름(소문자 ASCII): `"text"`, `"html"`, `"rtf"`. `"html"`은 **본문 조각**이다(문서 전체 아님). 텍스트는 비어 있지 않아야 한다.
- 상한: 텍스트 `MAX_CLIPBOARD`(1 MiB, 기존), 묶음 데이터 전체 `MAX_CLIPBOARD_RICH` = 3 MiB. 넘으면 서식을 모두 빼고 텍스트만(텍스트 자체가 1 MiB 초과면 아무것도 보내지 않음).
- 서식 없는 평범한 복사는 기존 `Msg::Clipboard { text }` 경로 그대로.
- 받은 묶음을 쓴 뒤에는 **클립보드를 다시 읽은 값**을 "공유된 것"으로 기록한다(왕복 변질 방지).
- RTF 추가만 실패하면 이미 쓴 텍스트·HTML은 두고 경고만 남긴다(되돌리지 않음).
- 클립보드 접근은 기존 클립보드 워커 스레드에서만. 클립보드 공유 꺼짐/일시 중지 규칙은 텍스트와 같다.
- 의존성 추가 후 `cargo deny --all-features check` 통과, Windows MSVC 정적 CRT 빌드와 mingw 크로스 빌드가 유지되어야 한다.
- 커밋 메시지와 PR 본문에 Claude 표시를 넣지 않는다. 푸시, PR, 머지, 태그는 사용자가 채팅에서 요청할 때만 한다. 버전 올림(0.6.0)은 이 계획 밖(별도 PR).
- 이 Mac은 디스크가 거의 찼다: cargo는 `CARGO_INCREMENTAL=0`으로 실행하고, `StorageFull`이 나면 `target/debug/incremental`을 지운다.

## 리뷰 초점

사용자에게 가장 먼저 문제가 될 입력 순서이며, 각 줄의 테스트는 해당 task에 있다.

1. 받은 묶음을 쓴 뒤 OS가 표현을 바꿔 놓아도(재읽기 값이 받은 값과 다름) 그 값이 상대에게 되돌아가지 않는다 (Task 3, 5).
2. 같은 글자인데 HTML/RTF만 다르면 새 내용으로 보내고, 완전히 같으면 다시 보내지 않는다 (Task 3).
3. 3 MiB를 넘는 서식은 에러 없이 텍스트만 가고, 텍스트 없는 묶음은 거절된다 (Task 2).
4. RTF는 UTF-8이 아닐 수 있는 바이트다. 변환 없이 그대로 오간다 (Task 1, 2).
5. 클립보드 공유가 꺼져 있으면 `ClipboardRich`를 받아도 쓰지 않는다 (Task 5).

---

### Task 1: 프로토콜 v8 — `ClipboardRich`

**Files:**
- Modify: `src/protocol.rs`
- Modify: `src/secure.rs`(프레임 크기 테스트가 `Msg::Clipboard`를 쓰는 곳은 그대로 두고, 필요하면 `ClipboardRich` 케이스만 추가)

**Interfaces:**
- Produces: `pub const MAX_CLIPBOARD_RICH: usize = 3 * 1024 * 1024;`, `pub struct ClipItem { pub format: String, pub data: Vec<u8> }`(`Serialize, Deserialize, Clone, Debug, PartialEq`), `Msg::ClipboardRich { items: Vec<ClipItem> }`, `pub const FMT_TEXT/FMT_HTML/FMT_RTF: &str` = `"text"`/`"html"`/`"rtf"`, `VERSION = 8`.

- [ ] **Step 1: 실패하는 테스트.** `src/protocol.rs`의 `tests`에: `rich_clipboard_roundtrips`(텍스트+HTML+RTF 바이트 `[0x7b, 0xff, 0x00]` 포함 묶음이 `write_msg`/`read_msg`로 왕복해 같다), `blob_variants_are_appended`에 `ClipboardRich`의 첫 바이트가 `BlobCancel`의 첫 바이트 + 1인지 확인하는 단언 추가(기존 단언 값은 바꾸지 않는다).
- [ ] **Step 2: 실행해 실패 확인.** `CARGO_INCREMENTAL=0 cargo test protocol` — 컴파일 에러(`ClipboardRich` 없음).
- [ ] **Step 3: 구현.** 위 Interfaces대로 추가. `VERSION`을 8로. `ClipboardRich`를 `Msg`의 끝에 둔다. 이 변경으로 `peer.rs`의 `match`가 비어 있다면 `Msg::ClipboardRich { .. } => {}`를 임시로 더해 컴파일만 맞춘다(Task 5에서 채운다).
- [ ] **Step 4: 통과 확인.** `CARGO_INCREMENTAL=0 cargo test` 전체 통과(버전 상수를 쓰는 `conn.rs` 테스트 포함). `grep -rn "v7\|protocol v7" src README.md README.ko.md`로 남은 "v7" 표기를 찾아 목록만 만들어 둔다(Task 6에서 고친다).
- [ ] **Step 5: 커밋.** `git commit -am "Protocol v8: ClipboardRich message"`

### Task 2: 묶음 순수 코드 (`clipbundle.rs`)

**Files:**
- Create: `src/clipbundle.rs`; `src/main.rs`에 `mod clipbundle;`

**Interfaces:**
- Consumes: Task 1의 `ClipItem`, `Msg`, `FMT_*`, `MAX_CLIPBOARD`, `MAX_CLIPBOARD_RICH`.
- Produces:
  - `#[derive(Clone, Debug, Default, PartialEq)] pub struct Bundle { pub text: String, pub html: Option<String>, pub rtf: Option<Vec<u8>> }`
  - `impl Bundle { pub fn fit(self) -> Option<Bundle>; pub fn to_msg(&self) -> Msg; pub fn from_items(items: &[ClipItem]) -> Option<Bundle>; pub fn is_rich(&self) -> bool }`
  - `pub fn html_fragment(doc: &str) -> &str`

규칙: `fit`은 텍스트가 비었거나 `MAX_CLIPBOARD` 초과면 `None`; 빈 문자열 HTML과 빈 RTF는 `None`으로 정리; 텍스트+HTML+RTF 합이 `MAX_CLIPBOARD_RICH` 초과면 서식을 모두 뺀다. `to_msg`는 서식이 없으면 `Msg::Clipboard { text }`, 있으면 `ClipboardRich`(항목 순서 text, html, rtf). `from_items`는 `"text"`가 없거나 비었으면 `None`, 모르는 이름은 무시, 같은 이름은 첫 번째만, 결과를 `fit`으로 거른다(UTF-8이 아닌 `"text"`/`"html"`은 해당 항목을 버린다 — text가 못 쓰면 `None`). `html_fragment`: 대소문자 무관하게 `<body ...>`의 닫는 `>` 다음부터 마지막 `</body>` 앞까지(닫는 태그가 없으면 끝까지), `<body`가 없으면 입력 그대로.

- [ ] **Step 1: 실패하는 테스트** (`#[cfg(test)]`, 각 테스트 이름이 동작): `fit_rejects_empty_and_oversize_text`, `fit_drops_formats_over_the_rich_limit_but_keeps_text`, `fit_normalizes_empty_html_and_rtf_to_none`, `to_msg_uses_the_plain_message_without_formats`, `to_msg_uses_rich_with_text_first`, `from_items_requires_text`, `from_items_ignores_unknown_and_keeps_the_first_duplicate`, `from_items_keeps_binary_rtf_untouched`(바이트 `[0x7b, 0x5c, 0xff, 0x00, 0x7d]`), `from_items_applies_the_rich_limit`, `html_fragment_takes_the_inside_of_body`(`<html><head><style>x</style></head><body class="a">안녕 <b>x</b></body></html>` → `안녕 <b>x</b>`), `html_fragment_is_case_insensitive`(`<BODY>…</BODY>`), `html_fragment_without_body_is_unchanged`, `html_fragment_without_closing_tag_takes_the_rest`.
- [ ] **Step 2: 실패 확인.** `cargo test clipbundle` — 컴파일 에러.
- [ ] **Step 3: 구현** 위 규칙대로. `html_fragment`는 ASCII 대소문자 무시 검색으로 구현하고 바이트 인덱스가 UTF-8 경계를 깨지 않게 한다(검색 대상이 모두 ASCII 태그 문자열이라 `str::find`에 소문자 복사본을 쓰는 방법도 가능: 인덱스는 같다).
- [ ] **Step 4: 통과 확인.** `cargo test clipbundle`, 이어서 전체 `cargo test`.
- [ ] **Step 5: 커밋.** `git add src/clipbundle.rs src/main.rs && git commit -m "Clipboard bundle: limits, wire items, HTML fragment"`

### Task 3: `SyncState`를 묶음 비교로

**Files:**
- Modify: `src/clipboard.rs`(`SyncState`와 그 테스트만)

**Interfaces:**
- Consumes: `Bundle`, `Bundle::fit`.
- Produces: `SyncState::outgoing(&mut self, b: Bundle) -> Option<Bundle>`(기존 `outgoing(String) -> Option<String>`을 대체; 반환값은 `fit`을 거친 값이고, 이미 공유한 값과 같으면 `None`), `SyncState::received(&mut self, b: Bundle)`. 이미지 쪽 메서드(`outgoing_image`, `forget_image`, `received_image`)와 "마지막 공유물 하나만 유효" 규칙은 그대로.

- [ ] **Step 1: 실패하는 테스트.** 기존 `sends_only_changes`, `text_and_image_dedup_do_not_interfere`를 `Bundle` 기반으로 옮겨 쓰고(`Bundle { text: "hi".into(), ..Default::default() }`), 새 테스트: `same_text_with_different_html_is_new`, `identical_rich_bundle_is_not_resent`, `oversize_formats_are_stripped_before_comparing`(서식이 큰 같은 묶음이 두 번째에는 `None`), `received_readback_suppresses_the_echo`(`received(b2)`로 "재읽기 값"을 기록한 뒤 `outgoing(b2)`가 `None`이고 받은 원본 `b1`은 새 내용으로 인정되는 순서로 단언).
- [ ] **Step 2: 실패 확인.** `cargo test clipboard::` — 컴파일 에러 또는 단언 실패.
- [ ] **Step 3: 구현.** `shared: Option<String>`을 `Option<Bundle>`로 바꾼다.
- [ ] **Step 4: 통과 확인.** 전체 `cargo test`. (워커가 아직 옛 시그니처를 부르면 Task 5 전까지 컴파일이 안 되므로, 이 task에서 워커의 두 호출부를 `Bundle { text, ..Default::default() }`로 임시 변환해 컴파일을 유지한다.)
- [ ] **Step 5: 커밋.** `git commit -am "SyncState compares whole clipboard bundles"`

### Task 4: RTF OS 계층 (`cliprtf.rs`)

**Files:**
- Create: `src/cliprtf.rs`; `src/main.rs`에 `mod cliprtf;`
- Modify: `Cargo.toml`

**Interfaces:**
- Produces: `pub fn read_rtf() -> Option<Vec<u8>>`(없거나 비어 있으면 `None`), `pub fn append_rtf(data: &[u8]) -> Result<(), String>`(기존 클립보드 내용을 지우지 않고 RTF를 추가). 지원하지 않는 OS에서는 `None`과 `Err("unsupported")`.

- Windows(`#[cfg(windows)]`): `clipboard-win`의 `register_format("Rich Text Format")`, `Clipboard::new_attempts(10)`, `raw::get_vec`, `raw::set_without_clear`. 읽은 값의 끝 NUL들을 잘라낸다. 쓸 때 NUL로 끝낸다.
- macOS(`#[cfg(target_os = "macos")]`): `NSPasteboard::generalPasteboard()`, `NSPasteboardTypeRTF`로 `dataForType`, 쓰기는 `addTypes_owner`로 RTF 형식을 추가한 뒤 `setData_forType`(기존 형식은 지우지 않는다).
- `Cargo.toml`: Windows 섹션에 `clipboard-win = "5"`, macOS 섹션에 arboard가 쓰는 것과 같은 메이저 버전의 `objc2 = "0.6"`, `objc2-app-kit = { version = "0.3", default-features = false, features = ["std", "NSPasteboard"] }`, `objc2-foundation = { version = "0.3", default-features = false, features = ["std", "NSData", "NSString", "NSArray"] }`(필요한 feature는 컴파일러가 알려 주는 대로 최소로 맞춘다).

- [ ] **Step 1: 테스트(수동 확인용).** `#[cfg(test)]`에 `#[ignore]`가 붙은 `rtf_roundtrip_through_the_real_clipboard`(arboard로 텍스트를 쓴 뒤 `append_rtf(br"{\rtf1\ansi hi}")`, `read_rtf()`가 같은 바이트를 돌려주고 텍스트도 남아 있음을 확인). CI에서는 돌지 않는다. 순수 로직은 Windows 전용 순수 함수 `trim_trailing_nuls(&[u8]) -> &[u8]`로 분리해 일반 테스트 `trim_trailing_nuls_removes_only_trailing_zeros`를 둔다(모든 OS에서 컴파일되게 `cfg` 밖에 둔다).
- [ ] **Step 2: 실패 확인.** `cargo test cliprtf` — 컴파일 에러.
- [ ] **Step 3: 구현** 위 설명대로. macOS의 Objective-C 호출은 메인 스레드가 아니어도 되는 `NSPasteboard` 읽기/쓰기만 쓴다.
- [ ] **Step 4: 확인.** `cargo build`, `cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo deny --all-features check`(macOS). Windows 코드는 이 Mac에서 컴파일되지 않으므로 `cargo check --target x86_64-pc-windows-gnu`가 가능하면 시도하고(디스크가 모자라면 건너뛰고 건너뛴 사실을 기록), CI가 최종 확인한다. `cargo tree`로 새로 늘어난 크레이트가 없는지 확인한다.
- [ ] **Step 5: 커밋.** `git add -A && git commit -m "RTF clipboard access on Windows and macOS"`

### Task 5: 워커와 피어 연결

**Files:**
- Modify: `src/clipboard.rs`, `src/peer.rs`

**Interfaces:**
- Consumes: Task 1~4 전부.
- Produces:
  - `trait ClipIo { fn read(&mut self) -> Bundle; fn write_base(&mut self, b: &Bundle) -> Result<(), String>; fn append_rtf(&mut self, rtf: &[u8]) -> Result<(), String>; }`
  - `struct ArboardIo { cb: arboard::Clipboard }` + `impl ClipIo`: `read`는 `get_text`(없으면 빈 문자열), arboard HTML 읽기를 `html_fragment`로 조각화, `cliprtf::read_rtf`; `write_base`는 HTML이 있으면 `set().html(조각, Some(텍스트))`, 없으면 `set_text`(텍스트는 `normalize_newlines`); `append_rtf`는 `cliprtf::append_rtf`.
  - `fn push_bundle(io: &mut dyn ClipIo, state: &mut SyncState, link: &Sender<Msg>) -> bool`: 텍스트가 있으면 `state.outgoing`을 거쳐 `to_msg()`를 보내고 `true`, 텍스트가 없으면 `false`(이미지 경로로 이어진다).
  - `fn apply_bundle(io: &mut dyn ClipIo, state: &mut SyncState, b: Bundle)`: `write_base` 실패 시 경고만 남기고 상태를 건드리지 않음; 성공 후 RTF가 있으면 `append_rtf`(실패해도 경고만); 마지막에 `io.read()`를 `state.received`로 기록. 텍스트의 줄바꿈 정규화는 `write_base` 안에서 한다.
  - `ClipSync::apply_rich(&self, b: Bundle)`와 `Cmd::ApplyRich(Bundle)`; `peer.rs`에서 `Msg::ClipboardRich { items }`를 `Bundle::from_items`로 풀어 `clip.apply_rich`로 보낸다(`None`이면 무시). 기존 `Msg::Clipboard { text }`는 `Bundle { text, ..Default }`로 같은 경로(`Cmd::Apply`)를 쓴다.

- [ ] **Step 1: 실패하는 테스트** (`clipboard.rs`의 `tests`, 가짜 `FakeIo { content: Bundle, base_fails: bool, rtf_fails: bool, rewrite: Option<Bundle> }`로 — `write_base`가 `content`를 텍스트·HTML로 갱신하고, `rewrite`가 있으면 재읽기 값을 그것으로 바꿔 OS의 변형을 흉내 낸다):
  - `push_sends_plain_text_with_the_old_message`, `push_sends_rich_bundle_when_html_or_rtf_present`, `push_skips_unchanged_bundle`, `push_returns_false_without_text`
  - `apply_writes_all_formats_and_records_the_readback`
  - `apply_does_not_echo_back_what_the_os_rewrote`(`rewrite` 설정 → 이후 `push_bundle`이 아무것도 보내지 않음)
  - `apply_keeps_text_and_html_when_rtf_append_fails`(`rtf_fails` → `write_base` 결과는 남고 상태에는 재읽기 값이 기록됨)
  - `apply_leaves_state_alone_when_the_base_write_fails`
  - `apply_normalizes_text_newlines_but_not_html_or_rtf`(Windows용 CRLF는 `normalize_newlines`가 담당하므로 `FakeIo`가 받은 값에서 HTML/RTF가 바이트 그대로인지만 확인)
  - `peer.rs`: 기존 라우팅 테스트 방식으로 `ClipboardRich`가 공유가 꺼져 있으면 쓰이지 않는지(`ClipSync::new(false)`에 `apply_rich` 호출 후 워커로 명령이 가지 않음을 `enabled()` 경로로 확인; 기존 `apply`의 테스트 방식을 따른다).
- [ ] **Step 2: 실패 확인.** `cargo test clipboard::` — 컴파일 에러.
- [ ] **Step 3: 구현.** 워커의 `Push`/`Apply`/`ApplyRich` 분기가 위 함수들을 부르게 하고, 이미지 경로는 `ArboardIo.cb`를 그대로 쓴다(이미지 로직은 바꾸지 않는다). 워커 시작 시 `ArboardIo { cb }`를 만든다.
- [ ] **Step 4: 통과 확인.** 전체 `cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`.
- [ ] **Step 5: 커밋.** `git commit -am "Send and apply rich clipboard bundles"`

### Task 6: 문서와 마무리 점검

**Files:**
- Modify: `README.md`, `README.ko.md`, `src/clipboard.rs`(모듈 설명 주석)
- Modify: 설계 문서의 상태 줄(구현됨 표시는 하지 않는다 — 릴리스 후에)

- [ ] **Step 1:** 두 README에서 프로토콜 표의 현재 버전을 v8로, 클립보드 설명을 "텍스트, 이미지, 서식(HTML/RTF)"으로 고친다. 서식은 설정 없이 클립보드 공유가 켜져 있으면 같이 간다는 한 문장과, 두 컴퓨터를 함께 올려야 한다는 한 문장을 더한다. 모듈 목록에 `clipbundle.rs`, `cliprtf.rs`를 더한다. Task 1 Step 4에서 모은 "v7" 표기 목록을 모두 확인해 맞는 곳만 고친다(이미지/조각 전송을 설명하는 "v7에서 추가" 같은 역사적 표기는 그대로 둔다).
- [ ] **Step 2:** `clipboard.rs` 맨 위 설명 주석을 "text, formatted text (HTML/RTF) and images"로 고친다.
- [ ] **Step 3: 전체 점검.** `CARGO_INCREMENTAL=0 cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test && cargo deny --all-features check` 모두 통과.
- [ ] **Step 4: 커밋.** `git commit -am "Document rich clipboard sharing"`

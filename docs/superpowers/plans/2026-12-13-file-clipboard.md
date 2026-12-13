# 파일 클립보드 구현 계획

> **에이전트 작업자에게:** 필수 하위 스킬: superpowers:executing-plans(또는 subagent-driven-development)로 task 단위로 구현한다. 단계는 체크박스(`- [ ]`)로 추적한다.

**목표:** Finder/탐색기에서 복사한 파일·폴더가 제어권을 따라 반대편 클립보드의 "파일 목록"으로 넘어가 붙여넣을 수 있게 한다(프로토콜 v10, 릴리스 0.7.0).

**구조:** 0.6.1의 묶음 전송(`filexfer.rs`)을 그대로 쓴다. 보내는 쪽 클립보드 워커가 제어권이 떠날 때 OS 클립보드에서 파일 목록을 읽어(`arboard` `get().file_list()`) 파일 워커에 `clip` 묶음으로 맡기고, 받는 쪽 파일 워커는 `clip` 묶음을 임시 폴더(`<temp>/LocalKVM-clip/`)에 받아 다 성공하면 클립보드 워커에 경로를 넘겨 `set().file_list()`로 올린다. 두 워커의 연결은 `FileSync`가 가진 콜백(`ClipHooks`)과 `ClipSync`가 가진 `FileSync` 핸들로 한다.

**기술:** 새 크레이트 없음(arboard 3.7.0이 macOS·Windows 파일 목록을 지원).

**설계:** `docs/superpowers/specs/2026-12-13-file-clipboard-design.md` (승인됨, 2026-12-13). 충돌하면 설계가 우선이다.

## 전역 제약

- `VERSION` 9 → 10. `Msg::FilesOffer`에 필드 `clip: bool`을 **마지막 필드**로 더한다(`#[serde(default)]` 없음). 변형 번호는 바꾸지 않는다(고정 테스트 유지).
- 한도 상수(`protocol.rs`): `MAX_CLIP_FILES_BYTES: u64 = 100 * 1024 * 1024`, `MAX_CLIP_FILES_COUNT: usize = 1_000`. 클립 묶음은 `MAX_BATCH_*`와 `MAX_FILE`도 그대로 받는다. 정확히 한도와 같은 크기·개수는 허용, 1 초과부터 거절.
- 클립 묶음의 `root`는 항상 `Some("clip")`이다(받는 쪽이 임시 폴더 안에 `claim_dir`로 만든다). 최상위 항목들은 그 폴더 바로 아래에 놓인다.
- 클립 묶음은 "받았어요/보냈어요" 알림과 다운로드 폴더를 쓰지 않는다. 실패 알림은 띄운다(취소·일시 중지는 기존대로 알림 없음).
- 사용자의 원본 파일은 읽기만 한다. 임시 폴더 밖의 어떤 것도 지우지 않는다.
- 클립보드 접근은 클립보드 워커 스레드에서만 한다.
- 커밋 메시지와 PR 본문에 Claude 표시를 넣지 않는다. 푸시, PR, 머지, 태그는 사용자가 채팅에서 요청할 때만 한다. 버전 올림(0.7.0)은 이 계획 밖(별도 PR).
- 이 Mac은 디스크가 거의 찼다: cargo는 `CARGO_INCREMENTAL=0`으로 실행하고, `StorageFull`이 나면 `target/debug/incremental`과 `lkvm-*` 임시 폴더를 지운다. 테스트의 임시 폴더는 `xfile::test_dir`을 쓰고 끝에 지운다.
- Windows 코드는 `cargo check --target x86_64-pc-windows-gnu`와 clippy로 확인한다. 실제 PC에서는 시험하지 못한다.

## 내 결정 (설계가 열어 둔 것)

- **반향 방지는 경로 검사로 한다.** 설계는 "올린 목록을 기억"이라 했지만, 목록의 경로 중 하나라도 `xfile::clip_staging_dir()` 아래면 보내지 않는 쪽이 더 단순하고 더 강하다(사용자가 목록을 고쳐 붙여도 안전). 기억은 하지 않는다.
- **같은 이름의 최상위 항목**(서로 다른 폴더에서 온 `a.txt` 둘)은 두 번째부터 `a (1).txt`, `a (2).txt`로 바꿔 보낸다(폴더는 `dir (1)`).
- **재시도 규칙:** 보내기가 `busy`, `paused`, `peer_paused`, `not_connected`, `timeout`으로 실패하면 지문을 잊어서 다음 넘김에서 다시 시도한다. 한도 초과나 읽기 실패는 잊지 않는다(같은 목록으로 반복 알림을 막는다).
- **지문**은 (경로, 크기, 수정 시각)의 해시이고, 폴더는 폴더 자체의 수정 시각까지만 본다.

## 리뷰 초점

1. Finder가 파일 복사와 함께 올리는 파일 이름 텍스트가 있어도 파일이 우선이고 텍스트는 가지 않는다 (Task 4).
2. 받아서 올린 임시 폴더의 파일이 제어권이 돌아갈 때 다시 상대에게 가지 않는다 (Task 4).
3. 복사 뒤 파일이 사라졌거나 읽을 수 없을 때, 한도 정확히 경계(100 MiB와 1,000개), 폴더만 있는 목록(빈 폴더 하나)이 모두 올바르게 처리된다 (Task 1, 2).
4. 일부 파일이 실패한 클립 묶음은 받는 쪽 클립보드를 건드리지 않는다 (Task 3).
5. 상대가 클립보드 공유를 끈 상태, 이미 다른 묶음이 진행 중인 상태에서 오가지 않고, 나중에 다시 시도된다 (Task 3, 5).

---

### Task 1: 프로토콜 v10과 클립 한도

**Files:**
- Modify: `src/protocol.rs` (VERSION, 상수, `FilesOffer.clip`, 테스트)
- Modify: `src/filexfer.rs`, `src/peer.rs` (`FilesOffer`를 만들거나 매칭하는 모든 곳, 테스트 포함)

**Interfaces:**
- Produces: `VERSION = 10`; `MAX_CLIP_FILES_BYTES`, `MAX_CLIP_FILES_COUNT`; `Msg::FilesOffer { batch, root, count, total, empty_dirs, clip: bool }`.

- [ ] **Step 1: 실패하는 테스트.** `protocol.rs`의 왕복 테스트에서 `clip: true`와 `clip: false`인 `FilesOffer`를 왕복시키고, `VERSION == 10`을 확인한다. 기존 변형 번호 고정 테스트(`blob_variants_are_appended`)가 그대로 통과해야 한다. `cargo test protocol`이 컴파일 오류로 실패(RED).
- [ ] **Step 2: 구현.** 상수와 필드를 더하고, 컴파일이 요구하는 모든 곳을 고친다. `filexfer.rs`가 보내는 제안은 지금은 `clip: false`, `on_offer`는 매개변수 `clip: bool`을 받되 아직 쓰지 않는다. 한도 경계 테스트용으로 `fn clip_within_limits(count: usize, total: u64) -> bool`(`count <= COUNT && total <= BYTES`)을 `protocol.rs`에 두고 경계 값(100 MiB, 100 MiB+1, 1000개, 1001개)을 단위 테스트한다.
- [ ] **Step 3:** `cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check` 통과. 커밋: `Protocol v10: clip flag on file offers and clipboard limits`.

### Task 2: 임시 폴더와 클립 훑기

**Files:**
- Modify: `src/xfile.rs` (`clip_staging_dir`, `clean_clip_staging`, `in_clip_staging`)
- Modify: `src/xscan.rs` (`scan_clip`)

**Interfaces:**
- Produces:
  - `xfile::clip_staging_dir() -> PathBuf` (`std::env::temp_dir().join("LocalKVM-clip")`)
  - `xfile::clean_clip_staging()` (그 폴더 전체를 지우고 다시 만들지 않는다)
  - `xfile::in_clip_staging(p: &Path) -> bool` (경로가 그 폴더 아래인가, 문자열 접두사가 아니라 구성 요소 단위)
  - `xscan::scan_clip(paths: &[PathBuf]) -> Result<Scan, ScanError>`: 최상위 항목이 파일이든 폴더든 섞여도 된다. 결과 `Scan.root == Some("clip".into())`, `items`의 `rel`은 최상위 이름으로 시작(`a.txt`, `dir/sub/b`), 빈 폴더는 `empty_dirs`(최상위 빈 폴더는 `dir`). 같은 최상위 이름은 `이름 (n)`으로 고유하게(확장자 앞). 심볼릭 링크 최상위 항목은 건너뛰고 `skipped_links`로 센다. 읽을 수 없는 최상위 항목은 `ScanError::Unreadable`. 한도는 기존 `Limits` 그대로.

- [ ] **Step 1: 실패하는 테스트** (`xfile.rs`, `xscan.rs`의 tests):
  - `in_clip_staging`: 폴더 자체와 그 아래는 참, `LocalKVM-clip-other/x`와 무관한 경로는 거짓.
  - `scan_clip`: 파일 둘+폴더 하나(안에 파일, 빈 하위 폴더) → `rel`이 정렬되고 `empty_dirs`에 하위 폴더; 이름이 같은 두 최상위 파일 → `a.txt`, `a (1).txt`; 비어 있는 폴더 하나만 → `items` 비고 `empty_dirs == ["폴더"]`; 심볼릭 링크 최상위 항목은 빠지고 센다(`#[cfg(unix)]`); 없는 경로 → `Unreadable`.
- [ ] **Step 2: 실패 확인** (컴파일 오류가 RED). **Step 3: 구현.** `scan_clip`은 `walk`를 최상위 항목마다 호출하는 얇은 함수로 만든다(기존 한도 검사 재사용). **Step 4:** 테스트 통과와 clippy. 커밋: `Staging folder for clipboard files and a mixed top-level scan`.

### Task 3: 파일 워커, 보내기와 받기

**Files:**
- Modify: `src/filexfer.rs`, `src/ipc.rs`, `src/protocol.rs`(필요 시)

**Interfaces:**
- Consumes: Task 1(`clip` 필드, 한도), Task 2(`scan_clip`, staging 함수).
- Produces:
  - `pub struct ClipHooks { pub received: Arc<dyn Fn(Vec<PathBuf>) + Send + Sync>, pub send_failed: Arc<dyn Fn() + Send + Sync> }`
  - `FileSync::set_clip_hooks(&self, hooks: ClipHooks)`
  - `FileSync::send_clip(&self, paths: Vec<PathBuf>, link: Sender<Msg>)`
  - `Event::Batch`에 필드 `clip: bool`(`#[serde(default)]`). 클립 묶음의 `FileState`/`Event::File` 진행 이벤트는 기존과 같다.
  - 실패 사유 문자열: `clip_too_large`(훑은 결과가 한도 초과), 그 밖은 기존(`unreadable`, `busy`, `paused`, `not_connected`, `timeout`, `too_many`…).

- [ ] **Step 1: 실패하는 테스트** (`filexfer.rs`의 기존 도우미 `receiver()`, `sender()`, `connected`, `final_batch` 사용):
  - 보내기: `send_clip`으로 파일 둘+폴더 하나 → 제안이 `root: Some("clip")`, `clip: true`, 올바른 `count/total/empty_dirs`.
  - 보내기 한도: 합계 100 MiB 정확히는 제안이 나가고, 1바이트 초과는 제안 없이 `Batch{clip: true, Failed{"clip_too_large"}}`; 파일 1001개는 같은 실패(희소 파일로 용량 없이 만든다).
  - 받기: 클립 제안을 받으면 파일이 `clip_staging_dir()` 아래 `clip/…`에 도착하고 다운로드 폴더(`self.dir`)에는 아무것도 없다. 모두 성공하면 `received` 훅이 최상위 항목의 경로(정렬, 폴더 포함)로 정확히 한 번 호출된다. 이 훅 호출 전에 `Event::Batch{clip: true, Done}`이 나간다.
  - 받기 실패: 파일 하나가 실패한 묶음은 `received`를 부르지 않고 `Batch{clip: true, ok>0, failed>0}`가 나간다. 취소·연결 끊김·침묵 시간 초과 뒤에도 부르지 않는다.
  - 새 클립 제안이 오면 이전 `clip` 임시 폴더 내용이 지워진다(`clean_clip_staging`).
  - 재시도: 클립 보내기가 `busy`로 거절되면(받는 쪽 역할을 손으로 하는 테스트) `send_failed` 훅이 불린다; `clip_too_large`와 `unreadable`에는 불리지 않는다.
  - 일반(비클립) 묶음의 기존 테스트는 모두 그대로 통과한다.
- [ ] **Step 2: 실패 확인. Step 3: 구현.** `Worker`에 `hooks: Option<ClipHooks>`; `SendBatch`와 `RecvBatch`에 `clip: bool`. 클립 보내기는 `scan_clip`으로 훑고 `finish_send`에서 한도를 검사한 뒤 일반 묶음 경로를 탄다(`FilesOffer.clip = true`). `on_offer`에서 `clip`이면 `claim_dir` 부모를 `clip_staging_dir()`로 하고(먼저 `clean_clip_staging`, 그다음 폴더 만들기), 일반 경로의 `cleaned/clean_stale`과 다운로드 폴더는 건드리지 않는다. `end_recv`에서 클립 묶음이 `Done`이고 `failed == 0`이면 root의 직접 자식을 경로 목록으로 `received`에 넘긴다. 클립 묶음의 이벤트에는 `clip: true`를 단다. `end_send`는 `Failed`의 사유가 재시도 대상(`busy`, `paused`, `peer_paused`, `not_connected`, `timeout`)이면 `send_failed`를 부른다. `ipc.rs` 왕복 테스트에 `clip` 필드를 더한다. **Step 4:** 전체 `cargo test`와 clippy. 커밋: `File worker: clipboard batches into a staging folder with hooks`.

### Task 4: 클립보드 워커

**Files:**
- Modify: `src/clipboard.rs`

**Interfaces:**
- Consumes: Task 3(`FileSync::send_clip`, `ClipHooks`, `xfile::in_clip_staging`).
- Produces:
  - `ClipIo`에 `fn read_files(&mut self) -> Vec<PathBuf>`와 `fn write_files(&mut self, paths: &[PathBuf]) -> Result<(), String>`(`ArboardIo`는 `get().file_list().unwrap_or_default()`, `set().file_list(paths)`).
  - `ClipSync::with_files(enabled: bool, files: FileSync) -> ClipSync`(기존 `new`는 파일 없이 그대로), `ClipSync::apply_files(&self, paths: Vec<PathBuf>)`, `ClipSync::forget_files(&self)`, `ClipSync::is_enabled(&self) -> bool`.
  - `fn push_files(io: &mut dyn ClipIo, state: &mut SyncState, send: &mut dyn FnMut(Vec<PathBuf>)) -> bool`: 파일 목록이 있어 처리했으면 `true`(이때 텍스트·이미지 경로를 타지 않는다).
  - `SyncState`에 파일 지문: `outgoing_files(fp: [u8; 32]) -> bool`(새 지문이면 기억하고 참), `forget_files()`; `Reset`과 `SyncState::default()`가 지운다.

- [ ] **Step 1: 실패하는 테스트** (가짜 `ClipIo` 사용, 기존 테스트 도우미를 따른다):
  - 파일 목록과 파일 이름 텍스트가 둘 다 있으면 `push_files`가 참이고 텍스트 메시지는 링크로 나가지 않으며 `send`는 목록으로 한 번 불린다.
  - 같은 목록을 두 번 푸시하면 두 번째는 `send`를 부르지 않되 참을 돌려준다(텍스트 경로로 새지 않는다); 크기나 수정 시각이 바뀌면 다시 보낸다; `forget_files` 뒤에는 다시 보낸다.
  - 목록의 경로가 하나라도 `in_clip_staging`이면 `send`를 부르지 않고 참을 돌려준다(반향 방지).
  - 파일 목록이 비면 거짓이고 기존 텍스트·이미지 테스트는 그대로 통과한다.
  - `apply_files`는 `write_files`를 부르고 실패하면 경고만 한다(패닉 없음).
- [ ] **Step 2: 실패 확인. Step 3: 구현.** 워커 루프의 `Cmd::Push`는 `push_files`를 먼저 부르고 참이면 `continue`. `send` 클로저는 `FileSync::send_clip(paths, link.clone())`. `Cmd::ApplyFiles(Vec<PathBuf>)`을 더한다. `ClipSync`가 파일 핸들이 없으면 `push_files`를 건너뛴다. `Cmd::Reset`/`Abort` 처리는 기존대로이고 `Reset`이 지문을 지운다. **Step 4:** 전체 테스트와 clippy, Windows 대상 clippy. 커밋: `Clipboard worker: share the copied file list`.

### Task 5: 엔진 연결과 GUI

**Files:**
- Modify: `src/peer.rs`, `src/gui/model.rs`, `src/gui/i18n.rs`, `src/gui/mod.rs`(필요 시)

**Interfaces:**
- Consumes: Task 3, 4.
- Produces: 새 i18n 문구 `FileFailClipTooLarge`("파일이 커서 클립보드로 넘기지 못했어요 (최대 100MB, 1,000개) · '파일 보내기…'를 쓰세요" / "Files too big to share through the clipboard (100 MB, 1,000 files at most). Use Send files…"), `FileFailClipFailed`.

- [ ] **Step 1: 실패하는 테스트:**
  - `peer.rs`: 클립보드 공유가 꺼져 있을 때 `clip: true` `FilesOffer`는 `FilesReply{accept:false, reason:"paused"}`로 거절된다(`clip: false`는 기존대로 받는다); `FilesOffer`의 라우팅 테스트는 `clip` 필드를 포함해 통과.
  - `model.rs`: `Event::Batch{clip: true, Done}`는 알림을 만들지 않고, `Failed{"clip_too_large"}`는 그 문구의 `Notice::Failed`를 만들며, `Failed{"paused"}`와 `Cancelled`는 알림이 없다. 비클립 묶음의 기존 테스트는 그대로.
  - `i18n.rs`: `file_error("clip_too_large")`가 새 문구를 돌려준다.
- [ ] **Step 2: 실패 확인. Step 3: 구현.** `Peer::new`에서 `files`를 먼저 만들고 `ClipSync::with_files(clipboard, files.clone())`로 `clip`을 만든 뒤 `files.set_clip_hooks(ClipHooks{ received: {clip을 복제해 apply_files 호출}, send_failed: {clip을 복제해 forget_files 호출} })`. `on_blob`의 `FilesOffer` 분기는 `clip`이면 `self.clip.is_enabled()`도 확인한다. 설정 화면의 "클립보드 공유" 설명 문구에 파일을 더한다(`i18n`). **Step 4:** 전체 테스트, clippy, Windows 대상 clippy, `cargo deny`. 커밋: `Wire file clipboard into the engine and GUI`.

### Task 6: 문서와 수동 확인 항목

**Files:**
- Modify: `README.md`, `README.ko.md`

- [ ] **Step 1:** 기능 설명(복사 → 커서 넘기기 → 붙여넣기, 100 MB/1,000개 한도와 한도 초과 시 알림, 임시 폴더, 앱을 다시 켜면 받은 파일이 지워짐)과 프로토콜 표(`FilesOffer`의 `clip`, "v10은 v9 이하와 연결되지 않는다")를 두 README에 영어·한국어로 반영한다.
- [ ] **Step 2:** `docs/superpowers/plans/` 이 파일 끝의 수동 확인 목록을 PR 본문에 옮긴다(아래).
- [ ] **Step 3:** `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`(2~3회), `cargo check --target x86_64-pc-windows-gnu`, `cargo deny --all-features check`. 커밋: `Document the file clipboard`.

## 수동 확인 항목 (실제 두 컴퓨터에서, 자동으로는 못 하는 것)

1. Mac Finder에서 파일 하나 복사 → 커서를 Windows로 → 탐색기에서 붙여넣기 → 파일이 생기는가.
2. Windows 탐색기에서 폴더 복사 → Mac으로 → Finder 붙여넣기. 폴더 구조와 빈 폴더가 맞는가.
3. 100 MB 넘는 파일 복사 → 알림이 뜨고 넘어가지 않는가. 바로 다시 넘겨도 알림이 반복되지 않는가.
4. 받은 파일을 붙여넣은 뒤 커서를 돌려보냈을 때 파일이 되돌아가지 않는가.
5. 텍스트나 이미지를 복사했을 때 이전처럼 동작하는가(파일 복사 직후 텍스트 복사 포함).
6. macOS에서 바탕화면·문서 폴더 파일을 처음 읽을 때 권한 창이 뜨는가.

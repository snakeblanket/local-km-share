# 여러 파일과 폴더 보내기 구현 계획

> **에이전트 작업자에게:** 필수 하위 스킬: superpowers:executing-plans(또는 subagent-driven-development)로 task 단위로 구현한다. 단계는 체크박스(`- [ ]`)로 추적한다.

**목표:** 트레이에서 파일 여러 개 또는 폴더 하나를 한 번에 보내고, 받는 쪽이 폴더 구조 그대로 저장한다(프로토콜 v9, 릴리스 0.6.1).

**구조:** 기존 파일 한 개 전송 장치(`blob.rs`의 조각 전송, `filexfer.rs`의 `Outgoing`/`BlobReceiver` 흐름)는 그대로 두고, 그 위에 **묶음(batch) 계층**을 얹는다. 보내는 쪽은 `FilesOffer` → `FilesReply` → 파일을 차례로 보내기 → `FilesDone`, 받는 쪽은 묶음 상태(루트 폴더, 개수, 누적 바이트, 마지막 수신 시각)로 한도를 지키고 파일 하나마다 저장 폴더를 정해 `BlobReceiver`에 준다. 파일 하나 보내기도 파일 1개짜리 묶음이다.

**기술:** Rust 표준 라이브러리(`std::fs`)만으로 폴더를 훑는다(새 크레이트 없음). `rfd`의 `pick_files`, `pick_folder`.

**설계:** `docs/superpowers/specs/2026-12-13-multi-file-and-folder-design.md` (승인됨, 2026-12-13). 이 계획은 설계에서 논증한다. 충돌하면 설계가 우선이다.

## 전역 제약

- `VERSION` 8 → 9. 새 메시지 `Msg::FilesOffer/FilesReply/FilesDone/FilesCancel`은 `Msg` **맨 끝**(`ClipboardRich` 다음)에 이 순서로 추가한다. 기존 변형 번호를 바꾸지 않는다(테스트가 고정).
- `BlobKind::File { name }` → `BlobKind::File { batch: u32, path: String }`.
- 한도 상수: `MAX_BATCH_FILES = 5_000`, `MAX_BATCH_BYTES = 2 GiB`, `MAX_BATCH_DIRS = 5_000`, `MAX_PATH_DEPTH = 32`, 파일 하나 `MAX_FILE`(기존 256 MiB). 받는 쪽 묶음 침묵 시간 초과 `BATCH_IDLE = 30 s`, 보내는 쪽 `FilesReply` 대기 `OFFER_REPLY = 10 s`.
- 받는 쪽 안전: 상대 경로는 `/`로 나눠 구성 요소마다 검사한다(빈 요소, `.`, `..`, `\`나 `:`를 포함한 요소 거절, 나머지는 `sanitize_name`). 만든 경로가 묶음의 루트 폴더 밖으로 나가지 않아야 하고, 기존 심볼릭 링크를 따라가지 않는다(`symlink_metadata`로 확인, 폴더는 `create_dir`로만 만든다).
- 파일 단위 실패는 묶음을 끝내지 않는다. 묶음 전체를 멈추는 것은 `FilesCancel`, 일시 중지, 연결 끊김, 침묵 시간 초과, `count` 초과 `BlobStart`뿐이다.
- 사용자가 직접 취소(`cancelled`)한 경우와 일시 중지(`paused`)는 OS 알림을 띄우지 않는다.
- 제외 파일 이름(대소문자 무시): `.DS_Store`, `Thumbs.db`, `desktop.ini`. 심볼릭 링크는 따라가지 않고 센다.
- 커밋 메시지와 PR 본문에 Claude 표시를 넣지 않는다. 푸시, PR, 머지, 태그는 사용자가 채팅에서 요청할 때만 한다. 버전 올림(0.6.1)은 이 계획 밖(별도 PR).
- 이 Mac은 디스크가 거의 찼다: cargo는 `CARGO_INCREMENTAL=0`으로 실행하고, `StorageFull`이 나면 `target/debug/incremental`과 `lkvm-*` 임시 폴더를 지운다. 테스트의 임시 폴더는 `xfile::test_dir`을 쓰고 끝에 지운다.

## 리뷰 초점

1. 악의적이거나 잘못된 상대 경로(`..`, 절대 경로, `C:`, `a/../../b`, 빈 요소, 역슬래시, 깊이 33)가 루트 폴더 밖에 파일이나 폴더를 만들지 못한다 (Task 2, 4).
2. 묶음 안의 파일 하나가 실패(읽기 불가, 거절, 디스크)해도 나머지는 계속되고 마지막 요약의 성공/실패 수가 맞다 (Task 4, 5).
3. 취소, 일시 중지, 연결 끊김, 30초 침묵 뒤에 반쪽 임시 파일이 남지 않고 양쪽 상태가 모두 정리되어 다음 묶음을 보낼 수 있다 (Task 4, 5).
4. `FilesOffer`의 `count`/`total`/`MAX_FILE`을 넘는 `BlobStart`가 디스크를 채우지 못한다(파일 하나 거절 vs 묶음 취소 구분) (Task 4).
5. 같은 이름의 폴더·파일이 이미 있어도 기존 것을 덮어쓰지 않고 `이름 (1)`로 받는다. 대소문자만 다른 이름도 같다 (Task 2, 4).

---

### Task 1: 프로토콜 v9

**Files:**
- Modify: `src/protocol.rs`, `src/blob.rs`(`spawn_send_file`, 수신기의 `BlobKind::File` 처리, 그 테스트), `src/filexfer.rs`(컴파일 맞춤만), `src/peer.rs`(`route`와 테스트)

**Interfaces:**
- Produces: 상수들(전역 제약), `BlobKind::File { batch: u32, path: String }`, `Msg::FilesOffer { batch: u32, root: Option<String>, count: u32, total: u64, empty_dirs: Vec<String> }`, `Msg::FilesReply { batch: u32, accept: bool, reason: Option<String> }`, `Msg::FilesDone { batch: u32, sent: u32, failed: u32 }`, `Msg::FilesCancel { batch: u32 }`, `VERSION = 9`. `blob::spawn_send_file(id: u32, batch: u32, path: String, file: fs::File, len: u64, link: Sender<Msg>) -> SendHandle`. `peer::route`는 `Files*` 메시지를 `Route::File`로 보낸다.

- [ ] **Step 1: 실패하는 테스트.** `protocol.rs`: 새 메시지 네 개(빈 목록과 한글·긴 경로 포함 `empty_dirs`)의 왕복, `blob_variants_are_appended`에 `FilesOffer`가 `ClipboardRich` + 1, 이어서 `FilesReply`, `FilesDone`, `FilesCancel`이 +2, +3, +4인 단언 추가. `peer.rs`: `route`가 `FilesOffer`/`FilesReply`/`FilesDone`/`FilesCancel`에 `Route::File`을 주는 테스트(기존 `route` 테스트 곁).
- [ ] **Step 2: 실패 확인.** `CARGO_INCREMENTAL=0 cargo test protocol peer::` — 컴파일 에러.
- [ ] **Step 3: 구현.** 위 Interfaces. `BlobKind::File` 필드 변경에 맞춰 `blob.rs`·`filexfer.rs`·`peer.rs`·`protocol.rs`의 모든 사용과 기존 테스트를 기계적으로 고친다(`File { name: x }` → `File { batch: 0, path: x }`; 수신기는 `path`의 마지막 구성 요소를 파일 이름으로 쓴다: `sanitize_name(path)`). `filexfer.rs`의 `start_send`는 `batch = 0`, `path = name`으로 `spawn_send_file`을 부른다(동작은 아직 그대로). `peer.rs`의 `on_blob`은 일시 중지 중 `FilesOffer`에도 `FilesReply { accept: false, reason: "paused" }`를 돌려준다(`BlobStart`의 `BlobCancel`처럼).
- [ ] **Step 4: 통과 확인.** 전체 `cargo test`(기존 파일 전송 테스트가 모두 그대로 통과해야 한다). `grep -rn "v8" src README.md README.ko.md`로 "v8" 표기 목록을 만들어 Task 8에서 쓴다.
- [ ] **Step 5: 커밋.** `git commit -am "Protocol v9: file batch messages"`

### Task 2: 받는 쪽 경로 도구 (`xfile.rs`)

**Files:**
- Modify: `src/xfile.rs`

**Interfaces:**
- Produces:
  - `pub fn safe_components(rel: &str) -> Option<Vec<String>>`: `/`로 나눈 모든 요소를 검사해(전역 제약) `sanitize_name`을 거친 요소 목록을 준다. 하나라도 거절 대상이면 `None`. 깊이 > `MAX_PATH_DEPTH`이면 `None`. 빈 문자열은 `None`.
  - `pub fn claim_dir(parent: &Path, name: &str) -> io::Result<PathBuf>`: `parent` 안에 `name`, 있으면 `name (1)`, `name (2)`…으로 폴더를 `create_dir`로 만들어(만들기 자체가 선점) 경로를 준다.
  - `pub fn ensure_subdir(root: &Path, comps: &[String]) -> io::Result<PathBuf>`: `root` 아래에 구성 요소 폴더들을 `create_dir`로 만들고(이미 폴더면 통과, 파일이거나 심볼릭 링크면 에러) 마지막 경로를 준다. 결과는 항상 `root` 안이다.
  - `pub fn is_junk(name: &str) -> bool`: 제외 파일 이름(대소문자 무시).

- [ ] **Step 1: 실패하는 테스트:** `safe_components_rejects_traversal_and_odd_paths`(`..`, `a/../b`, `/abs`, `C:/x`, `a\\b`, 빈 요소 `a//b`, 빈 문자열, 깊이 33 → `None`; `a/b/c.txt` → `["a","b","c.txt"]`; 한글과 공백 허용), `safe_components_sanitizes_each_component`(`CON/aux.txt`가 Windows 예약어 규칙을 따름: 기존 `sanitize_name` 결과와 같다), `claim_dir_never_reuses_an_existing_folder`(`d`, `d (1)`, `d (2)`; 대소문자만 다른 `D`도 기존 `d`가 있으면 충돌로 보는지는 파일 시스템 따라 다르므로 `create_dir` 실패를 `(1)`로 처리하는 방식만 확인), `ensure_subdir_creates_nested_folders_inside_root`, `ensure_subdir_refuses_a_file_in_the_way`, `ensure_subdir_refuses_a_symlink`(`#[cfg(unix)]`), `is_junk_ignores_case`.
- [ ] **Step 2: 실패 확인.** `cargo test xfile` — 컴파일 에러.
- [ ] **Step 3: 구현.**
- [ ] **Step 4: 통과 확인.** `cargo test xfile`, 이어서 전체.
- [ ] **Step 5: 커밋.** `git commit -am "Path tools for received folders"`

### Task 3: 보내는 쪽 훑기 (`xscan.rs`)

**Files:**
- Create: `src/xscan.rs`; `src/main.rs`에 `mod xscan;`

**Interfaces:**
- Consumes: Task 1의 한도 상수, Task 2의 `is_junk`.
- Produces:
  - `pub struct Item { pub path: PathBuf, pub rel: String, pub len: u64 }`
  - `pub struct Scan { pub root: Option<String>, pub items: Vec<Item>, pub empty_dirs: Vec<String>, pub total: u64, pub skipped_links: u32 }`
  - `pub enum ScanError { Unreadable, TooMany, TooLarge(String) }`(`TooLarge`는 `MAX_FILE`을 넘는 파일 또는 총 용량 초과; 문자열은 그 파일 이름 또는 빈 문자열)
  - `pub fn scan(paths: &[PathBuf], folder: bool) -> Result<Scan, ScanError>`: `folder == false`면 `paths`의 각 일반 파일을 `rel = 파일 이름`으로(`root = None`), `folder == true`면 `paths[0]` 폴더를 훑어 `root = 폴더 이름`, `rel = 폴더 안의 상대 경로(/ 구분)`. 항목은 경로 사전순(`/` 기준 정렬)으로 안정적으로 정렬. 심볼릭 링크는 건너뛰고 `skipped_links`로 센다. `is_junk` 파일은 조용히 뺀다. 읽을 수 없는 하위 폴더나 파일은 훑기에서 빼고 `Unreadable` 에러로 만들지 **않는다**(묶음 시작 때 일부만 읽히는 것은 허용; 첫 인자 자체가 읽을 수 없거나 `folder`인데 폴더가 아니면 `Unreadable`). 항목 수 > `MAX_BATCH_FILES` 또는 빈 폴더 수 > `MAX_BATCH_DIRS`이면 `TooMany`, 총 용량 > `MAX_BATCH_BYTES` 또는 파일 하나 > `MAX_FILE`이면 `TooLarge`. 깊이 > `MAX_PATH_DEPTH`인 하위는 `TooMany`로 취급한다.

- [ ] **Step 1: 실패하는 테스트** (`xfile::test_dir` 사용): `scan_files_without_root`, `scan_folder_keeps_relative_paths_sorted`, `scan_skips_symlinks_and_counts_them`(`#[cfg(unix)]`), `scan_leaves_out_junk_files`, `scan_reports_empty_folders`(비어 있는 하위 폴더만), `scan_folder_that_is_a_file_is_unreadable`, `scan_missing_path_is_unreadable`, `scan_too_many_files`(`MAX_BATCH_FILES + 1`개의 빈 파일: 디스크를 아끼려 `#[cfg(test)]`용 작은 한도를 쓰도록 `scan_with_limits(paths, folder, Limits)`로 내부 함수를 두고 테스트는 작은 값으로), `scan_file_over_the_limit_is_too_large`(희소 파일 `set_len(MAX_FILE + 1)`), `scan_total_over_the_limit_is_too_large`(작은 한도), `scan_too_deep`.
- [ ] **Step 2: 실패 확인.** `cargo test xscan` — 컴파일 에러.
- [ ] **Step 3: 구현** (`std::fs::read_dir`와 `symlink_metadata`).
- [ ] **Step 4: 통과 확인.** 전체 `cargo test`.
- [ ] **Step 5: 커밋.** `git add -A && git commit -m "Scan files and folders to send"`

### Task 4: 받는 쪽 묶음 (`filexfer.rs`, `blob.rs`)

**Files:**
- Modify: `src/filexfer.rs`, `src/blob.rs`

**Interfaces:**
- Consumes: Task 1~2.
- Produces:
  - `BlobReceiver::set_file_dir(&mut self, dir: PathBuf)`: 다음 파일을 받을 폴더를 바꾼다(기존 `with_files`의 `dir`은 처음 값). 수신기는 다른 일은 바꾸지 않는다.
  - `filexfer.rs` 내부 `RecvBatch { id: u32, root: Option<PathBuf>, dir: PathBuf, count: u32, total: u64, files: u32, bytes: u64, ok: u32, failed: u32, display: String, last_msg: Instant, current: Option<String> }`과 다음 동작:
    - `FilesOffer`: 일시 중지는 Task 1에서 `peer.rs`가 이미 거절한다. 여기서는 이미 받는 묶음이나 받는 중인 파일이 있으면 `busy`, `count > MAX_BATCH_FILES`·`empty_dirs.len() > MAX_BATCH_DIRS`는 `too_many`, `total > MAX_BATCH_BYTES`는 `too_large`로 `FilesReply { accept: false, reason }`. 수락하면: `root`가 있으면 `xfile::claim_dir(receive_dir, sanitize_name(root))`로 루트 폴더를 만들고, `empty_dirs`는 `safe_components` + `ensure_subdir`로 만든다(하나라도 검사에 실패하면 묶음 전체를 `invalid`로 거절하고 이미 만든 루트 폴더는 지운다). `FilesReply { accept: true }`. 첫 묶음 수락 전에 지금처럼 `clean_stale`을 한 번 한다.
    - `BlobStart { kind: File { batch, path }, len }`: 열려 있는 묶음의 번호와 다르면 `BlobCancel`(조용히). `files + 1 > count`이면 묶음 전체를 `FilesCancel`로 끝낸다. `len > MAX_FILE` 또는 `bytes + len > total`이면 그 파일만 `BlobCancel`하고 `failed += 1`. `path`를 `safe_components`로 풀어(`None`이면 그 파일만 `BlobCancel`, `failed += 1`) 마지막 요소는 파일 이름, 앞의 요소들은 `ensure_subdir(root 또는 receive_dir, ...)`로 만든다(루트가 없고 요소가 둘 이상이면 거절). 그 폴더를 `set_file_dir`로 준 뒤 기존 `receiver.on_start`로 받는다. 저장 실패는 `failed += 1`, `disk`.
    - 파일 하나가 `FileDone`이면 `ok += 1`, `bytes += len`.
    - `FilesDone { batch, sent, failed }`: 열려 있는 묶음의 번호와 같으면 묶음을 끝내고 `Event::Batch`를 보낸다.
    - `FilesCancel`, `abort(reason)`: 묶음 전체를 끝내고(받던 파일의 임시 파일은 `Drop`이 지운다) `Event::Batch`의 실패/취소로 알린다. 침묵 `BATCH_IDLE` 초과도 `timeout`으로 같다(`tick`에서 검사, `FilesCancel`을 보낸다).
  - 묶음 상태가 없을 때 오는 `Files*`/`File` `BlobStart`는 조용히 거절한다.

- [ ] **Step 1: 실패하는 테스트** (`filexfer.rs`의 `tests`, 기존 두 워커 연결 도구 `connected`를 재사용하고 손으로 메시지를 넣는 방식은 기존 `fs.blob_msg` 테스트를 따른다): `offer_accepted_creates_the_root_folder_and_replies`, `offer_over_the_limits_is_refused_with_the_reason`(`too_many`, `too_large`), `offer_while_busy_is_refused`, `offer_with_a_bad_empty_dir_is_refused_and_leaves_nothing`, `root_folder_name_taken_becomes_name_1`, `file_is_saved_at_its_relative_path_under_the_root`, `traversal_path_skips_only_that_file`(`../x`, `a/../../x`, 절대 경로: 그 파일의 `BlobCancel`, 루트 밖에 아무것도 생기지 않고 다음 파일은 받는다), `file_over_the_declared_total_is_refused_but_the_batch_goes_on`, `file_over_max_file_is_refused_but_the_batch_goes_on`, `more_files_than_count_cancels_the_whole_batch`, `files_done_ends_the_batch_with_the_counts`(`Event::Batch`: 성공/실패 수, 경로는 루트 폴더), `files_done_of_another_batch_is_ignored`, `cancel_ends_the_batch_and_removes_the_temp_file`, `batch_times_out_after_the_idle_time`(`BATCH_IDLE`을 테스트용으로 줄일 수 있게 `Worker`의 필드로 두고 `new_with`가 기본값을 준다), `multi_file_batch_without_root_saves_into_the_download_folder`(경로 필드는 받은 폴더 자체), `blob_start_without_an_open_batch_is_refused`. `Event::Batch`는 Task 6에서 정의하므로 이 task에서는 `ipc.rs`에 **타입만 먼저** 더한다(아래 Task 6 정의 그대로(`folder` 필드 포함), 직렬화 테스트는 Task 6에서).
- [ ] **Step 2: 실패 확인.** `cargo test filexfer` — 컴파일 에러 또는 단언 실패.
- [ ] **Step 3: 구현.** 기존 단일 파일 수신 흐름(`on_start`의 `is_file_id`/한도 검사, `answer`)은 묶음 안에서 재사용하고, 묶음 밖(묶음 번호 없는 옛 방식)의 `BlobStart`는 더 이상 받지 않는다. 진행 이벤트 `Event::File`에 `index`/`count`는 Task 6에서 채우므로, 여기서는 `RecvBatch.files + 1`과 `count`를 이벤트 보낼 자리에 넘길 수 있게 둔다.
- [ ] **Step 4: 통과 확인.** 전체 `cargo test`.
- [ ] **Step 5: 커밋.** `git commit -am "Receive file batches: limits, safe paths, summary"`

### Task 5: 보내는 쪽 묶음 (`filexfer.rs`)

**Files:**
- Modify: `src/filexfer.rs`

**Interfaces:**
- Consumes: Task 1~4.
- Produces:
  - `FileSync::send_files(&self, paths: Vec<PathBuf>, folder: bool, link: Option<Sender<Msg>>, paused: bool)`(기존 `send`를 대체: 파일 하나는 `send_files(vec![path], false, …)`), `FileSync::cancel(&self)`(`Cmd::Cancel`: 진행 중인 보내기와 받기를 모두 `FilesCancel`로 끝내고 이유 `cancelled`).
  - 보내는 쪽 묶음 상태 `SendBatch { id, items: VecDeque<Item>, count, total, display, root, state: WaitingReply(Instant) | Sending, ok, failed, skipped_links }`과 다음 동작:
    - 시작: 연결 없음 `not_connected`, 일시 중지 `paused`, 이미 보내는 묶음이 있으면 `busy`, `xscan::scan` 실패는 `unreadable`/`too_many`/`too_large`로 `Event::Batch` 실패. 성공이면 `FilesOffer`를 보내고 `OFFER_REPLY` 동안 `FilesReply`를 기다린다(초과는 `timeout`, 거절은 그 `reason`을 그대로 `Event::Batch` 실패로).
    - `accept` 뒤 파일을 차례로 보낸다: 항목마다 열어서(열 수 없으면 `failed += 1`, 다음 항목) 기존 `spawn_send_file`로 보낸다(전송 id 규칙은 기존 그대로). 한 파일의 끝은 기존 규칙(받는 쪽의 전체 길이 확인 응답)이며, 받는 쪽이 그 파일을 `BlobCancel`하면 `failed += 1`로 세고 다음으로 간다. 항목이 모두 끝나면 `FilesDone { sent: ok, failed }`를 보내고 `Event::Batch`를 완료로 낸다.
    - `FilesCancel`을 받거나 `cancel`/`abort`가 오면 현재 파일을 취소하고(`SendEvent::Cancel`, `BlobCancel`) 묶음을 끝낸다. 받는 쪽이 보내는 `FilesCancel`은 `cancelled`.
  - 표시 이름: 루트가 있으면 루트 이름, 파일 하나면 그 이름, 여러 개면 첫 파일 이름 + 개수는 이벤트의 `count`로 모델이 표현한다(이벤트의 `name`은 첫 파일 이름).

- [ ] **Step 1: 실패하는 테스트** (두 워커 연결): `one_file_is_a_batch_of_one_and_arrives`(기존 `two_workers_transfer_a_file_end_to_end`를 새 API로 옮김), `several_files_arrive_in_order_with_counts`, `folder_arrives_with_its_structure_and_empty_folders`, `folder_name_taken_arrives_as_name_1`, `a_vanished_file_is_skipped_and_counted`(훑은 뒤 파일 하나를 지우고 보냄 → 요약 `failed == 1`, 나머지 도착), `a_file_the_receiver_refuses_is_skipped_and_the_rest_arrive`, `offer_refused_reports_the_reason`(`busy`), `no_reply_times_out`(`OFFER_REPLY`를 테스트용으로 줄일 수 있게 필드로), `scan_errors_are_reported_without_an_offer`(`too_large`, `unreadable`: 링크로 아무것도 나가지 않는다), `second_send_while_a_batch_runs_is_busy`, `cancel_stops_both_ends_and_leaves_no_part_files`, `pause_abort_ends_the_batch_on_both_ends`, `not_connected_and_paused_are_reported`, `the_next_batch_works_after_a_cancelled_one`. 기존 `send` 사용 테스트(`missing_file_is_unreadable` 등)는 새 API와 `Event::Batch`로 옮긴다.
- [ ] **Step 2: 실패 확인.** `cargo test filexfer` — 컴파일 에러 또는 단언 실패.
- [ ] **Step 3: 구현.**
- [ ] **Step 4: 통과 확인.** 전체 `cargo test`, `cargo clippy --all-targets -- -D warnings`.
- [ ] **Step 5: 커밋.** `git commit -am "Send file batches: offer, queue, skip failures, cancel"`

### Task 6: IPC, 엔진 연결

**Files:**
- Modify: `src/ipc.rs`, `src/conn.rs`, `src/peer.rs`

**Interfaces:**
- Produces:
  - `Command::SendFiles { paths: Vec<String>, folder: bool }`(`SendFile` 대체), `Command::CancelFiles`.
  - `Event::File`에 `index: u32`, `count: u32` 필드(`#[serde(default = "one")]`, 1부터; 파일 하나면 1/1). 이 이벤트는 **진행 줄용**이다.
  - `Event::Batch { dir: FileDir, name: String, folder: bool, count: u32, ok: u32, failed: u32, result: BatchResult }`(`folder`: 루트 폴더가 있는 묶음), `enum BatchResult { Done { path: Option<String> }, Failed { reason: String }, Cancelled }`(`Done`: 묶음이 끝났다(일부 파일이 실패했을 수 있음, `ok`/`failed`로 구분), 받는 쪽만 `path`가 루트 폴더·파일·받은 폴더). 실패 이유 문자열: 기존 + `too_many`, `invalid`.
  - `EngineLink::send_files(&self, paths: Vec<String>, folder: bool)`, `EngineLink::cancel_files(&self)`(기본 구현은 빈 동작, `Peer`가 `files.send_files(...)`/`files.cancel()`로 구현).
- [ ] **Step 1: 실패하는 테스트:** `ipc.rs`의 직렬화 왕복(`SendFiles`, `CancelFiles`, 모든 `BatchResult`, `Event::File`의 `index`/`count` 기본값: `index`/`count`가 없는 JSON이 1/1로 읽힘), `conn.rs`의 가짜 엔진 테스트(기존 `send_file_command_reaches_the_engine` 방식으로 `SendFiles`와 `CancelFiles`가 엔진에 닿는지).
- [ ] **Step 2: 실패 확인.** `cargo test ipc conn::` — 컴파일 에러.
- [ ] **Step 3: 구현.** `Command::SendFile`과 이를 쓰던 곳(`conn.rs`, `gui`)을 새 명령으로 옮긴다(GUI 쪽은 Task 7에서 마무리하므로 여기서는 컴파일만 맞춘다).
- [ ] **Step 4: 통과 확인.** 전체 `cargo test`.
- [ ] **Step 5: 커밋.** `git commit -am "IPC: SendFiles, CancelFiles, batch events"`

### Task 7: GUI (모델, 트레이, 알림, 문구)

**Files:**
- Modify: `src/gui/model.rs`, `src/gui/tray.rs`, `src/gui/mod.rs`, `src/gui/i18n.rs`

**Interfaces:**
- Consumes: Task 6의 이벤트와 명령.
- Produces:
  - 모델: `Event::File`은 진행 줄만 갱신한다(알림, 로그, `last_received`는 건드리지 않는다). `Event::Batch`가 끝 상태를 만든다: 로그 한 줄, `Done` 받는 쪽이면 `last_received = path`와 `Notice::Received { name, count }`(성공 수 `ok > 0`일 때만), 실패면 `Notice::Failed { dir, name, count, ok, reason }`(이유 `paused`와 `cancelled`, 결과 `Cancelled`는 알림 없음), 트레이 줄은 끝 요약 10초 유지.
  - 표시: `batch_title(name, count)`는 `count == 1`이면 이름, 폴더 묶음은 이름 그대로(`Event::Batch.name`은 루트 폴더 이름 또는 첫 파일 이름이고, 폴더 여부는 `folder`로 안다), 여러 파일이면 "a.jpg 외 11개"/"a.jpg and 11 more". 진행 줄은 `count > 1`이면 "받는 중 3/12: a.jpg · 45%". 알림 문구는 설계의 표시 이름 규칙대로("받았어요: 사진 (12개)" 폴더, "받았어요: a.jpg 외 11개" 여러 파일, 파일 하나는 기존 문구), 일부 실패한 완료는 "받았어요: 사진 (11/12개, 1개 실패)".
  - 트레이 항목: `SendFiles(bool)`(문구 "파일 보내기…", 여러 개 선택), `SendFolder(bool)`("폴더 보내기…"), `CancelTransfer`(보내기나 받기가 진행 중일 때만 보임, "전송 취소"), `ShowReceived`는 `last_received`를 연다. `Model::can_send_file`은 이름 유지(묶음이 진행 중이면 `false`).
  - `mod.rs`: `rfd::FileDialog::pick_files()`, `pick_folder()`를 UI 스레드에서 열고 `Command::SendFiles`를 보낸다. `CancelTransfer`는 `Command::CancelFiles`.
  - 퍼센트 갱신으로 메뉴가 다시 그려지는 횟수를 줄이기 위해, 진행 줄 문자열이 바뀌지 않으면 트레이를 다시 만들지 않는다는 기존 동작을 유지하고, 정수 퍼센트가 같으면 문자열이 같으므로 이미 충족된다(별도 코드 없이 테스트로 고정).
- [ ] **Step 1: 실패하는 테스트:** 모델: `batch_done_raises_one_notice_for_the_folder`(`Received { name, count }`), `progress_events_do_not_raise_notices`, `partial_batch_notice_says_how_many`, `cancelled_and_paused_batches_raise_no_notice`, `failed_batch_notice_carries_the_reason`, `batch_titles_for_one_file_a_folder_and_many_files`(한국어/영어), `progress_line_shows_the_position_in_a_batch`, `last_received_is_the_batch_path`, `batch_summary_expires_after_ten_seconds`, `can_send_file_is_false_while_a_batch_runs`; 트레이: `send_files_send_folder_and_cancel_items_follow_the_state`(전송 중에만 취소 항목, 연결 없으면 둘 다 비활성). 기존 `file_lines…`, 알림 테스트를 새 이벤트에 맞춰 고친다.
- [ ] **Step 2: 실패 확인.** `cargo test gui::` — 컴파일 에러 또는 단언 실패.
- [ ] **Step 3: 구현.** i18n에 새 문구(`MenuSendFiles`, `MenuSendFolder`, `MenuCancelTransfer`, 묶음 진행/완료/실패 문구, `FileFailTooMany`, `FileFailInvalid`)와 기존 `MenuSendFile`의 문구 갱신을 더한다. Windows 메뉴에서 `&`가 니모닉이 되는 기존 한계(파일 이름에 `&`)는 그대로 둔다.
- [ ] **Step 4: 통과 확인.** 전체 `cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`, `cargo check --target x86_64-pc-windows-gnu`(디스크가 모자라면 건너뛰고 사실을 기록).
- [ ] **Step 5: 커밋.** `git commit -am "GUI: send files and folders, batch progress, cancel, notices"`

### Task 8: 문서와 마무리 점검

**Files:**
- Modify: `README.md`, `README.ko.md`, 설계 문서(상태는 바꾸지 않는다)

- [ ] **Step 1:** 두 README에서 "Send file…" 설명을 "Send files… / Send folder…"로 고치고, 한도(5,000개·2 GiB·파일 하나 256 MiB), 폴더 이름이 겹치면 `이름 (1)`, 심볼릭 링크 제외와 `.DS_Store`류 제외, 실행 권한과 `.app` 번들은 보존되지 않음, 전송 취소를 적는다. 프로토콜 표를 v9로 고치고 새 메시지 네 개와 `BlobKind::File { batch, path }`를 적는다. Task 1 Step 4의 "v8" 표기 목록을 확인해 맞는 곳만 고친다(역사적 표기는 그대로). "v9은 v8 이하와 통신하지 않습니다" 한 줄을 더한다.
- [ ] **Step 2: 전체 점검.** `CARGO_INCREMENTAL=0 cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test && cargo deny --all-features check` 모두 통과.
- [ ] **Step 3: 커밋.** `git commit -am "Document file batches and folders"`

# 끌어다 놓기 시험판 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 설계 1단계의 다섯 가지를 두 컴퓨터에서 확인해, 본 구현을 이 방법으로 할지 정한다.

**Architecture:** 본 프로젝트와 분리된 작은 crate(`spikes/dragdrop/`) 하나. OS마다 `read`(끄는 파일 알아내기)와 `drag`(주입한 누름으로 끌기 시작, 늦춘 놓기) 두 명령. 네트워크와 LocalKVM 코드는 쓰지 않는다.

**Tech Stack:** Rust. macOS `objc2`/`objc2-app-kit`/`core-graphics`, Windows `windows` 0.62(+ `windows-core`의 `implement`).

**Spec:** [2026-12-25-drag-and-drop-design.md](../specs/2026-12-25-drag-and-drop-design.md)

## Global Constraints

- 버리는 코드다. 단위 테스트를 쓰지 않고(설계의 "시험판"), 본 crate(`src/`, 루트 `Cargo.toml`)를 고치지 않는다.
- `spikes/dragdrop/Cargo.toml`에 빈 `[workspace]`를 두어 본 빌드에서 빠지게 한다. 본 구현 PR에는 넣지 않는다.
- 허용하는 끌기 작업은 복사뿐이다.
- 버튼이 눌린 채 끝나면 안 된다. 어떤 경로로 끝나든(오류, 60초 경과) 왼쪽 버튼 떼기를 주입한다.
- 브랜치 `feature/drag-and-drop`. Claude 공동 작성자 표시 없음.

## 결과를 가르는 질문

| # | 질문 | 확인 명령 |
|---|---|---|
| Q1 | Mac: 다른 앱이 끄는 파일 경로를 읽는가 | `dragspike read` |
| Q2 | Mac: 주입한 누름으로 파일 끌기가 시작되는가 | `dragspike drag` |
| Q3 | Windows: 가장자리 창으로 끄는 파일 경로를 받는가 | `dragspike.exe read` |
| Q4 | Windows: 주입한 누름으로 `DoDragDrop`이 시작되는가 | `dragspike.exe drag` |
| Q5 | 양쪽: 아직 없는 파일·폴더를 끌어 올렸을 때 받을 준비를 하고, 늦게 놓으면 받는가 | `drag --delay 5` |

---

### Task 1: Mac 시험판

**Files:**
- Create: `spikes/dragdrop/Cargo.toml`, `spikes/dragdrop/src/main.rs`, `spikes/dragdrop/src/mac.rs`

**Interfaces:**
- Produces: CLI `dragspike read` / `dragspike drag [--delay <초>]` (Task 2가 같은 모양을 Windows에 만든다).

동작:
- `read`: 왼쪽 버튼이 눌려 있는 동안 `NSPasteboardNameDrag`의 `changeCount`가 누르기 전과 달라지고 파일 URL이 있으면 한 번 `FILES: <경로, …>`를 출력한다.
- `drag`: `<임시 폴더>/dragspike/<실행 번호>/` 아래의 `late.txt`와 `late-folder/inside.txt` 경로를 정하되 **만들지 않는다**. 3초 뒤 커서 밑에 테두리 없는 작은 창을 띄워 왼쪽 누름을 주입하고 두 경로로 `beginDraggingSession`. 이벤트 탭이 실제 마우스 이동을 `LeftMouseDragged`로 바꾼다. 사용자의 **클릭**은 삼키고 "놓기"로 본다: `--delay`초(기본 0) 뒤에 파일을 만들고 그 자리에서 왼쪽 떼기를 주입한다. 각 단계를 `DOWN`, `DRAG STARTED`, `RELEASE REQUESTED`, `FILES CREATED`, `UP`, `ENDED op=<값>`으로 출력한다.

- [ ] **Step 1:** 브랜치를 만들고 설계·계획 문서를 커밋한다.
- [ ] **Step 2:** `read`를 구현한다.
- [ ] **Step 3:** `drag`를 구현한다.
- [ ] **Step 4:** 빌드한다. Run: `cargo build --manifest-path spikes/dragdrop/Cargo.toml` Expected: 오류 없이 `Finished`.
- [ ] **Step 5:** 커밋한다: `spike: drag and drop on macOS`.

### Task 2: Windows 시험판

**Files:**
- Create: `spikes/dragdrop/src/win.rs`
- Modify: `spikes/dragdrop/src/main.rs`, `spikes/dragdrop/Cargo.toml`

**Interfaces:**
- Consumes: Task 1의 CLI 모양과 출력 단어.
- Produces: `spikes/dragdrop/target/x86_64-pc-windows-gnu/release/dragspike.exe`

동작:
- `read`: 주 화면 오른쪽 끝에 왼쪽 버튼이 눌린 채 닿으면 커서 밑에 거의 투명한 최상위 창(`IDropTarget` 등록)을 띄운다. `DragEnter`에서 `CF_HDROP`를 읽어 `FILES: …`와 창을 띄운 뒤 걸린 ms를 출력하고, 창을 닫고 Esc를 주입한다. 150ms 안에 안 오면 `NO FILES`.
- `drag`: Task 1과 같은 흐름을 `SendInput` 누름, `CF_HDROP` 데이터 객체, `DoDragDrop`(복사만), 저수준 마우스 훅(실제 클릭을 삼키고 지연 뒤 떼기 주입)으로. `ENDED`에는 `DoDragDrop`의 결과와 effect를 출력한다.

- [ ] **Step 1:** `read`를 구현한다.
- [ ] **Step 2:** `drag`를 구현한다.
- [ ] **Step 3:** 교차 빌드한다. Run: `cargo build --release --target x86_64-pc-windows-gnu --manifest-path spikes/dragdrop/Cargo.toml` Expected: `Finished`, 위 exe가 있다.
- [ ] **Step 4:** 커밋한다: `spike: drag and drop on Windows`.

### Task 3: 두 컴퓨터에서 확인하고 결과 기록

**Files:**
- Modify: `docs/superpowers/specs/2026-12-25-drag-and-drop-design.md` (끝에 "시험판 결과" 절)

사용자가 직접 실행한다. LocalKVM은 일시 중지해 둔다.

- [ ] **Step 1 (Mac):** `read`를 켜고 Finder에서 파일 하나, 폴더 하나를 끌어 본다. (Q1)
- [ ] **Step 2 (Mac):** `drag`, 그다음 `drag --delay 5`를 Finder, 브라우저 업로드 칸, 메신저에 놓는다. 각 대상에서 강조 표시가 뜨는지, 파일과 폴더가 들어가는지 적는다. (Q2, Q5)
- [ ] **Step 3 (Windows):** exe를 PC로 옮겨 `read`와 탐색기 끌기. (Q3)
- [ ] **Step 4 (Windows):** `drag`, `drag --delay 5`를 탐색기, 브라우저, 메신저에. (Q4, Q5)
- [ ] **Step 5:** 결과를 설계에 적고 판단한다. Q1~Q4 중 하나라도 안 되거나, Q5에서 메신저·브라우저가 받지 않으면 본 구현 전에 설계를 다시 정한다.

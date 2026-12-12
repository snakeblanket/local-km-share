# local-kvm

[English](README.md) | **한국어**

같은 LAN의 Windows와 macOS가 마우스/키보드를 **서로** 공유하는 소프트웨어 KVM입니다(Mouse Without Borders 방식). 어느 쪽 마우스든 화면 끝으로 밀면 상대 화면으로 넘어가고, 그쪽 키보드로 상대를 조작합니다. 같은 OS끼리도 됩니다. 단일 바이너리입니다.

두 컴퓨터는 처음 한 번 **6자리 코드로 페어링**하고, 이후 모든 통신(키 입력, 클립보드, 마우스 이동)은 암호화됩니다. 역할(서버/클라이언트) 구분은 없습니다. 같은 LAN에서 서로를 자동으로 찾고(mDNS), 페어링된 상대와는 켜질 때마다 자동으로 다시 연결합니다.

## 설치

### macOS
1. `LocalKVM-<버전>.dmg`를 열고 **LocalKVM**을 **응용 프로그램** 폴더로 끌어다 놓습니다.
2. 응용 프로그램 폴더에서 LocalKVM을 실행합니다. Dock 아이콘 없이 메뉴 막대에만 아이콘이 생기고, 처음에는 안내 창이 열립니다.

### Windows
1. `local-kvm.exe`를 원하는 폴더에 두고 더블클릭합니다. 트레이에 아이콘이 생기고, 처음에는 안내 창이 열립니다.
2. 코드 서명이 없어서 처음 실행할 때 "Windows의 PC 보호" 창이 뜹니다. **추가 정보** > **실행**을 누릅니다.

권한과 방화벽 설정은 안내 창이 단계마다 알려 줍니다.

## 실행과 페어링

처음 실행하면 4단계 안내가 열립니다: **권한 → 기기 찾기 → 연결 코드 → 배치**. 두 컴퓨터 모두에서 Local KVM을 실행하고 같은 네트워크에 둡니다. 안내 화면 아래의 **문제 해결** 링크로 첫 연결 전에도 로그, 방화벽 자동 설정(Windows), 엔진 다시 시작을 쓸 수 있습니다.

1. **권한:** macOS는 **손쉬운 사용**과 **입력 모니터링**에 LocalKVM을 켭니다(**설정 열기** 버튼, 켜는 즉시 자동으로 확인됩니다). **로컬 네트워크**는 다음 단계에서 묻는 창이 뜨면 허용합니다. Windows는 곧 뜨는 "액세스 허용" 창에서 **개인 네트워크**에 체크하고 허용합니다.
2. **기기 찾기:** 양쪽 컴퓨터에서 이 화면(**새 기기 연결**)을 열어 둡니다. 같은 네트워크의 상대가 목록에 나타나면 고릅니다. 목록에 없으면 **주소 직접 입력**으로 상대의 IP 주소를 입력합니다.
3. **연결 코드:** 목록에서 고른 컴퓨터의 화면에 6자리 코드가 뜹니다. 그 코드를 목록에서 고른 쪽(지금 앞에 있는 컴퓨터)에 입력합니다. 이 코드로 상대 컴퓨터가 맞는지 확인한 뒤 암호화 연결을 만들고, 이후 통신은 모두 암호화됩니다. 세 번 틀리면 요청이 끝나고 처음부터 다시 해야 합니다.
4. **배치:** 상대 화면이 내 화면의 어느 쪽에 있는지 끌어서 놓습니다. 상대 컴퓨터에는 반대쪽이 자동으로 저장됩니다. **완료**를 누른 뒤 마우스를 그쪽 화면 끝으로 밀어 보세요.

이미 연결된 뒤 다른 컴퓨터를 추가하려면 설정에서 **다른 기기 연결**을 누릅니다. **신뢰하는 상대는 한 대**이므로 다른 컴퓨터와 연결하면 기존 상대를 대신합니다.

### 메뉴 막대/트레이 메뉴

macOS는 메뉴 막대, Windows는 트레이의 아이콘으로 열고, 창을 닫아도 앱은 계속 실행됩니다. 아이콘 모양으로 연결 상태를 알 수 있습니다.

- **공유 켜기:** 끄면 연결은 유지하되 입력은 모두 이 컴퓨터에 그대로 전달되고 가장자리를 넘어가지 않습니다.
- **가장자리로 넘기기:** 끄면 커서를 화면 끝으로 밀어도 넘어가지 않고, 전환 단축키로만 넘어갑니다.
- **전환 단축키:** `Ctrl+Alt+K`(Mac은 Control+Option+K). 내 컴퓨터를 쓰는 중이면 상대로 넘기고, 상대를 조작하는 중이면 돌아오고, 상대가 나를 조작하는 중이면 제어권을 가져옵니다. 가장자리 설정과 상관없이 동작하며, 이 키는 상대에게 전달되지 않습니다. 바꾸려면 설정 > 일반의 **전환 단축키** 버튼을 누르고 원하는 키 조합을 누르세요(Ctrl·Alt·Shift 중 하나 이상 + 글자, 숫자, F1–F12; Esc는 취소). 같은 곳에서 끄거나 기본값으로 되돌릴 수 있고 바로 적용됩니다. `config.toml`의 `switch_hotkey`(예: `"alt+shift+f9"`, 끄기는 `"off"`)로도 바꿀 수 있습니다.
- **클립보드 공유**
- **설정…**
- **종료:** 엔진은 눌린 키/버튼을 해제하고 커서 잠금을 풀고 종료합니다.
- **다시 연결…:** 상대가 더 이상 이 컴퓨터를 신뢰하지 않거나 같은 이름의 컴퓨터가 새 기기 키로 응답할 때(재설치 등)만 나타납니다. 누르면 연결 코드를 다시 입력하는 안내가 열립니다.

### 설정

설정은 자동 저장됩니다(macOS `~/Library/Application Support/local-kvm/`, Windows `%APPDATA%\local-kvm\`에 `config.toml`과 기기 키 `identity.key`). 예시는 [config.example.toml](config.example.toml)에 있습니다.

| 탭 | 내용 |
|---|---|
| 배치 | 상대 화면 위치 끌어서 바꾸기, **연결 해제**, **다른 기기 연결** |
| 키보드·마우스 | 스크롤 방향 반대로, 가장자리 여백, 수식 키(Windows ↔ Mac), 한/영 키 |
| 일반 | 이 컴퓨터 이름, 로그인 시 자동 실행, 언어 |
| 문제 해결 | 로그 복사, 엔진 다시 시작, 기기 ID, **방화벽 자동 설정**(Windows), **권한 설정 열기**(macOS) |

- **연결 해제:** 서로의 키를 지웁니다. 연결돼 있으면 상대도 이 컴퓨터를 잊습니다. 다시 쓰려면 새 기기 연결부터 합니다.
- **배치 동기화:** 연결이 끊긴 동안 바꾼 배치는 다음에 연결될 때 상대에 전해집니다. 양쪽이 모두 바꿨다면 기기 ID가 작은 쪽의 배치를 따릅니다. 다시 연결하면 요청한 쪽의 배치를 기준으로 맞춥니다.
- **코드 추측 방지:** 실패한 시도마다 1초씩 기다리고, **새 기기 연결**을 연 동안 실패한 시도가 모두 10번이면 연결 요청 받기를 스스로 닫습니다. 요청은 **새 기기 연결**이 열려 있는 컴퓨터만 받고, 그렇지 않은 컴퓨터는 아무것도 띄우지 않고 거절합니다.
- GUI는 같은 실행 파일을 엔진 프로세스(`local-kvm --supervised --config <경로>`)로 띄웁니다. 엔진은 이 형태로만 실행되며 CLI 모드는 없습니다.
- **v7은 v6 이하와 통신하지 않습니다.** 양쪽 모두 같은 버전으로 업데이트하세요. 한쪽이 옛 버전이면 연결되지 않고 로그에 "peer runs an older version"이 남습니다.
- **v6는 v5와 통신하지 않습니다.** 양쪽 모두 같은 버전으로 업데이트하세요. 한쪽이 옛 버전이면 연결되지 않고 로그에 "peer runs an older version"이 남습니다. v5의 `role`/`peer` 설정은 무시되므로 업데이트 후 한 번 연결해야 합니다.

### 문제 해결

- **Windows 방화벽:** 연결이 안 되면 설정 > **문제 해결** > **방화벽 자동 설정**을 누릅니다(관리자 권한 확인 창이 뜹니다). 직접 추가하려면 아래 [방화벽과 권한](#방화벽과-권한)을 참고합니다.
- **macOS 로컬 네트워크:** 상대 컴퓨터가 목록에 나타나지 않으면 시스템 설정 > 개인정보 보호 및 보안 > **로컬 네트워크**에서 LocalKVM이 켜져 있는지 확인합니다. 설정 > **문제 해결** > **권한 설정 열기** 버튼은 **손쉬운 사용** 화면을 엽니다(로컬 네트워크는 위 경로에서 직접 켭니다). 직접 빌드한 ad-hoc 서명 앱은 다시 빌드할 때마다 서명이 바뀌어 권한을 다시 켜야 할 수 있습니다(Developer ID로 서명한 배포본은 그대로 유지됩니다).
- **연결 중이 오래 걸릴 때:** 상대 컴퓨터가 켜져 있고 Local KVM이 실행 중인지, 같은 Wi-Fi(네트워크)인지 확인합니다. 상대 앱을 다시 설치했다면 **다시 연결…**을 눌러 연결 코드를 다시 입력합니다. 재설치된 쪽의 기기 ID가 더 작으면 남은 쪽은 이를 알아채지 못하고 계속 '연결 중'으로 남으니, 이때도 새로 연결합니다.
- 엔진이 계속 멈추면 **문제 해결**의 로그를 복사해 확인합니다.

## 동작

각 컴퓨터는 항상 세 상태 중 하나입니다.

| 상태 | 의미 |
|---|---|
| Local | 자기 입력은 자기에게 |
| Forwarding | 내 커서가 `edge`를 넘어감: 내 입력을 상대에게 보내고 여기서는 막음 |
| Controlled | 상대 입력이 여기 주입됨 |

- Local에서 커서가 전체 데스크톱(모든 모니터)의 `edge`에 닿으면 `EnterScreen`을 보내고 Forwarding이 됩니다. 커서는 잠기고(Windows는 화면 중앙에 고정, macOS는 마우스와 커서 연결 해제) 이동량만 보냅니다.
- Controlled 쪽은 주입된 커서를 같은 `edge` 바깥으로 밀면 `LeaveScreen`을 보내 제어권을 돌려줍니다.
- **Controlled 상태에서 그 컴퓨터의 마우스/키보드를 직접 쓰면** 즉시 제어권을 되찾습니다(마우스 3px 이상 이동, 클릭, 키 누름, 스크롤). 상대는 Local로 돌아갑니다.
- 직접 주입한 입력은 로컬 입력으로 오인하지 않습니다. Windows는 OS의 injected 플래그로, macOS는 주입 이벤트에 붙인 표식(`kCGEventSourceUserData`)으로 구분합니다. 그래서 Windows의 커서 주입도 `SetCursorPos` 대신 `SendInput`(절대 좌표)을 씁니다.
- 전환 전에 로컬에서 눌린 키나 버튼의 UP은 막지 않고 통과시킵니다(키가 눌린 채로 남는 것을 방지).
- 클립보드: 커서가 다른 컴퓨터로 넘어갈 때 떠나는 쪽의 클립보드 텍스트를 상대 클립보드에 넣습니다. 텍스트(최대 1 MiB, 줄바꿈은 OS에 맞게 CRLF/LF로 변환)와, 클립보드에 복사한 스크린샷 같은 이미지(PNG, 최대 16 MiB·6400만 픽셀)를 공유합니다. 이미지는 클립보드에 텍스트가 없을 때만 보냅니다. 이미지를 보내는 동안에도 입력은 밀리지 않습니다. 끄려면 `clipboard = false` 또는 메뉴의 **클립보드 공유**를 끕니다. 클립보드도 암호화된 채널로만 전송됩니다.
- 긴급 탈출은 Forwarding 중인 컴퓨터의 키보드에서 `Ctrl+Alt+Shift+Q`(Mac은 Control+Option+Shift+Q)입니다. 제어권이 즉시 돌아오고 상대는 눌린 키/버튼을 모두 해제합니다.
- 5초 동안 TCP로 아무것도 오지 않거나 연결이 끊기면 양쪽 모두 Local로 돌아가고 주입한 키/버튼을 해제합니다. 페어링된 두 컴퓨터 중 `device_id`가 작은 쪽이 2초마다 재접속합니다.

## 구조

```
src/
  main.rs            엔진 시작: 설정/기기 키 로드, 권한 확인, conn + peer 연결
  config.rs          config.toml (설정 + 페어링된 상대 한 대)
  identity.rs        기기 ID와 X25519 고정 키 (identity.key)
  conn.rs            역할 없는 연결 관리자: 탐색, 페어링, 재연결, 배치 동기화, 연결 해제
  pairing.rs         6자리 코드 SPAKE2 페어링
  secure.rs          Noise KK 암호화 TCP 채널 + UDP 키 유도
  udpcrypt.rs        UDP 마우스 패킷 AEAD (할당 없음)
  discovery.rs       mDNS 광고/탐색 (_lkvm._tcp)
  ipc.rs             GUI <-> 엔진 JSON-line 이벤트/명령
  peer.rs            대칭 엔진: Local/Forwarding/Controlled 상태 머신, 입력 주입, UDP
  protocol.rs        Msg(TCP) / MotionPacket(UDP), postcard 직렬화
  input.rs           Edge, RawEvent, HookHandler, 긴급 탈출 단축키 판정
  keymap.rs          Windows VK <-> macOS keycode 표, 수식키 리맵, 한/영·한자 키
  net.rs             암호화 TCP writer(하트비트 포함)
  clipboard.rs       클립보드(텍스트·이미지) 공유 워커
  blob.rs            조각 전송: 창을 두는 송신기, 수신 상태 머신
  clipimg.rs         클립보드 이미지의 PNG 인코드/디코드와 크기 제한
  gui/               안내 창·설정 창(egui) + 트레이/메뉴 막대, 엔진을 자식 프로세스로 실행
  status.rs          종료 시 정리
  platform/windows.rs  SetWindowsHookExW(WH_MOUSE_LL/WH_KEYBOARD_LL), SendInput
  platform/macos.rs    CGEventTapCreate, CGEventCreate*Event + CGEventPost, Accessibility 확인
```

### 프로토콜 (v7)

양쪽 모두 TCP와 UDP 24800에서 기다립니다. 연결은 평문 `Hello` 교환으로 시작하고, 그 뒤의 모든 메시지는 암호화됩니다.

| 단계 | 메시지 | 내용 |
|---|---|---|
| 평문 | `Hello` | 버전, 기기 ID, 이름, OS, 포트, 목적(`Pair`/`Resume`). 버전이 다르면 여기서 끊음 |
| 평문 | `Accepted` / `PairRejected` | 받는 쪽의 답. 페어링 모드가 아니거나 신뢰하지 않는 기기면 `PairRejected` |
| 페어링 | `PairSpake`, `PairSealed`, `PairFailed` | 6자리 코드로 SPAKE2, 서로의 기기 정보를 코드에서 나온 키로 봉인해 교환 (최대 3회) |
| 핸드셰이크 | Noise `KK_25519_ChaChaPoly_BLAKE2s` | 페어링 때 저장한 서로의 고정 키로 인증. 거는 쪽이 initiator |
| 암호화 TCP | `Heartbeat`, `EnterScreen`, `LeaveScreen`, `MouseButton`, `Key`, `ReleaseAll`, `Clipboard`, `UdpStatus`, `Motion` | v5와 같은 의미. 64 KiB 단위 레코드로 나눠 보냄(최대 4 MiB) |
| 암호화 TCP | `SetLayout{edge}` | 보낸 쪽 기준 상대 위치. 받는 쪽은 반대쪽을 저장 |
| 암호화 TCP | `Unpair` | 보낸 쪽이 이 기기를 잊음. 받는 쪽도 잊음 |
| 암호화 TCP | `BlobStart{id, kind, len}`, `BlobChunk{id, data}`, `BlobAck{id, received}`, `BlobEnd{id}`, `BlobCancel{id}` | 조각 전송(클립보드 이미지를 PNG로). 조각은 32 KiB이고 확인 응답 없는 조각은 최대 4개라서, 뒤에 줄 선 키 입력과 하트비트가 밀리지 않음. 방향당 한 건이며, 클립보드 공유가 꺼져 있거나 일시 중지이면 받는 쪽이 거절. `kind = File`은 예약만 되어 있고 지금은 거절 |
| UDP | `session | seq | ChaCha20-Poly1305` | 마우스 이동/스크롤. 키는 핸드셰이크에서 유도, 세션마다 새 키 |
| UDP | 이동량 0인 암호화 패킷 | 1초마다 보내는 keepalive (방화벽 상태 유지와 UDP 수신 확인용). 인증된 패킷만 UDP 수신으로 인정 |

- 받는 쪽은 인증에 실패하거나, `seq`가 이전보다 오래되었거나, 다른 `session`/다른 IP에서 온 UDP 패킷을 버립니다.
- 첫 암호화 메시지를 받은 뒤에야 연결된 것으로 봅니다(가로챈 핸드셰이크를 재전송해도 연결되지 않음).
- 스크롤 단위는 1/120 notch(Windows 기준)입니다.

## 빌드

Rust(stable)가 필요합니다: <https://rustup.rs>

```
cargo build --release          # 각 OS에서 직접 빌드
cargo test                     # 단위 테스트
```

산출물은 `target/release/local-kvm`(Windows는 `local-kvm.exe`)입니다. Windows에서 직접 빌드하려면 MSVC 툴체인(Visual Studio Build Tools)이 필요합니다.

Mac에서 Windows용 exe를 만들 수도 있습니다(MinGW 크로스 빌드, 결과물 `dist/windows/local-kvm.exe`):

```
brew install mingw-w64
rustup target add x86_64-pc-windows-gnu
./scripts/build-windows.sh
```

## 배포본 만들기

서명·공증된 macOS DMG와 Windows exe를 만드는 방법은 [docs/RELEASE.md](docs/RELEASE.md)에 있습니다. 로컬 서명 설정(`scripts/release.local.env`) 없이 `./scripts/bundle-macos.sh`를 실행하면 내 Mac에서만 쓸 수 있는 ad-hoc 빌드가 됩니다.

## 방화벽과 권한

- 양쪽 모두 **TCP와 UDP 24800** 수신, 그리고 기기 찾기용 **mDNS(UDP 5353)** 를 허용합니다. UDP 24800이 막혀 있어도 마우스 이동이 암호화된 TCP로 대신 전달되지만(로그에 경고가 나옴) UDP가 더 부드럽습니다. mDNS가 막혀 있으면 상대 주소를 직접 입력해 페어링할 수 있습니다.
- Windows는 엔진이 처음 연결을 열 때 뜨는 "액세스 허용" 창에서 **개인 네트워크**를 허용하면 됩니다(프로그램 단위 규칙이라 위 포트를 모두 덮습니다). 직접 추가하려면 관리자 PowerShell에서:
  ```
  New-NetFirewallRule -DisplayName "local-kvm" -Direction Inbound -Program "C:\경로\local-kvm.exe" -Action Allow -Profile Private
  ```
- macOS는 시스템 설정 > 개인정보 보호 및 보안 > **손쉬운 사용**과 **입력 모니터링**에 LocalKVM을 켭니다. 권한이 없으면 안내 창이 켜는 방법을 알려 줍니다. "들어오는 연결 허용"과 "로컬 네트워크" 팝업이 뜨면 허용합니다.
- Windows에서 관리자 권한으로 실행된 창(작업 관리자, UAC 창 등)에는 입력이 전달되지 않을 수 있습니다. 필요하면 local-kvm도 관리자로 실행하세요.

Local KVM은 하루에 한 번쯤 GitHub에서 새 릴리스가 있는지 확인하고(이 저장소의 최신 릴리스를 묻는 요청만 보냅니다), 있으면 메뉴에 "업데이트 있음"을 보여 줍니다. 설정 > 일반의 **업데이트 확인**으로 끄거나 **지금 확인**으로 바로 확인할 수 있습니다.

릴리스에 프로젝트의 업데이트 키로 서명한 설치 파일이 있으면, 앱이 백그라운드에서 내려받아(이 저장소의 릴리스에서만) 앱에 들어 있는 키로 서명을 확인하고, 메뉴에 **업데이트하고 다시 시작**을 보여 줍니다. 누르기 전에는 아무것도 설치하거나 재시작하지 않습니다. 확인에 실패하면 파일을 설치하지 않고 예전처럼 릴리스 페이지를 엽니다. `target/`에서 실행했거나 임시(ad-hoc) 서명한 빌드는 스스로 업데이트할 수 없습니다.

로그 수준은 환경 변수 `RUST_LOG=debug`로 바꿉니다(엔진 로그는 설정의 문제 해결 탭에 표시됩니다).

## 키 매핑

서로 OS가 다를 때만 수식키를 바꾸고, **입력을 받는(Controlled) 쪽의 설정**이 적용됩니다. 기본값은 키보드에서 같은 위치끼리 잇는 `Ctrl↔Control`, `Alt↔Option`, `Win↔Command`(좌우는 같은 쪽끼리)이고 양방향으로 같은 표를 씁니다.

- Mac 키보드로 Windows 조작: Mac의 Command가 Windows의 Win 키로, Option이 Alt로, Control이 Ctrl로 입력됩니다.
- Windows 키보드로 Mac 조작: Windows의 Ctrl이 Mac의 Control로, Win 키가 Command로 입력됩니다.
- Command를 Windows Ctrl처럼 쓰고 싶다면 받는 쪽에서 `lctrl = "command"`, `lwin = "control"`로 바꿉니다.

`config.toml`의 `[keymap]` 또는 설정의 **키보드·마우스** 탭에서 바꿉니다. 키 표는 US 배열 기준이며 `src/keymap.rs`의 `PAIRS`에서 수정합니다.

한국어 키보드: Windows의 한/영 키(오른쪽 Alt 자리인 경우 포함)는 Mac 쪽 `[keymap] hangul` 설정에 따라 `Control+Space`(기본), Caps Lock, F18 중 하나로 입력되고, 한자 키는 `Option+Return`이 됩니다. Windows 쪽에서 `hangul = "capslock"`이면 Mac의 Caps Lock이 Windows에서 한/영 키가 됩니다.

## 알려진 제한

- 한 번에 두 대만 연결됩니다.
- 모니터가 여러 대면 OS의 디스플레이 배치를 그대로 씁니다. 커서는 내 모니터들 사이를 자유롭게 오가고, 전체 데스크톱의 `edge` 쪽 바깥 끝에서만 상대로 넘어갑니다. 그 끝에 닿은 모니터가 아니면 넘어가지 않습니다. 모니터 배치를 바꾸면 연결을 끊지 않아도 몇 초 안에 반영됩니다.
- 표에 없는 키는 받는 쪽에서 무시합니다. Mac이 입력을 보내는 동안에는 이런 키(fn, 키패드 Enter 등)도 Mac에 입력되지 않습니다.
- Mac의 스크롤은 "자연스러운 스크롤" 설정이 이미 반영된 값을 보냅니다. 방향이 반대로 느껴지면 받는 쪽에서 `invert_scroll_y = true`로 바꿉니다.

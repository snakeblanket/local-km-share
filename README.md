# local-kvm

같은 LAN의 Windows와 macOS가 마우스/키보드를 **서로** 공유하는 소프트웨어 KVM입니다(Mouse Without Borders 방식). 어느 쪽 마우스든 화면 끝으로 밀면 상대 화면으로 넘어가고, 그쪽 키보드로 상대를 조작합니다. 같은 OS끼리도 됩니다. 단일 바이너리이고, 암호화와 인증은 없으니 신뢰하는 LAN에서만 쓰세요.

`role`(`master`/`client`)은 **누가 접속을 기다리고 누가 접속하는지**만 정합니다. 연결된 뒤에는 양쪽이 똑같이 동작합니다.

## 설치

### macOS
1. `LocalKVM-<버전>.dmg`를 열고 **LocalKVM**을 **응용 프로그램** 폴더로 끌어다 놓습니다.
2. 응용 프로그램 폴더에서 LocalKVM을 실행합니다.
3. 시스템 설정 > 개인정보 보호 및 보안에서 **손쉬운 사용**과 **입력 모니터링**에 LocalKVM을 켜고, 앱을 다시 실행합니다.
4. "들어오는 네트워크 연결 허용" 창이 뜨면 허용합니다.

### Windows
1. `local-kvm.exe`를 원하는 폴더에 두고 더블클릭합니다.
2. 코드 서명이 없어서 처음 실행할 때 "Windows의 PC 보호" 창이 뜹니다. **추가 정보** > **실행**을 누릅니다.
3. 방화벽 허용 창이 뜨면 **개인 네트워크**를 허용합니다. 창이 뜨지 않으면 아래 [방화벽과 권한](#방화벽과-권한)을 참고합니다.

## GUI로 실행 (권장)

인자 없이 실행하면 설정 창과 트레이 아이콘이 뜹니다. 연결 방식, 주소, 방향, 키 매핑을 입력하고 **Start**를 누르면 됩니다. 설정은 자동 저장됩니다(macOS `~/Library/Application Support/local-kvm/config.toml`, Windows `%APPDATA%\local-kvm\config.toml`). 창을 닫으면 트레이로 숨고, 트레이 메뉴에서 Show/Start/Stop/Quit을 쓸 수 있습니다.

- **Connection**: 한쪽은 `Wait for the other machine`(= `role = "master"`), 다른 쪽은 `Connect to the other machine`(= `role = "client"`)을 고르고 기다리는 쪽 주소를 넣습니다.
- **Other machine is on my**: 내 화면 기준 상대 컴퓨터가 있는 쪽입니다. **양쪽 다** 설정하고, 서로 반대여야 합니다(Mac에서 `right`면 Windows에서 `left`). 창에 상대 쪽에 넣을 값이 표시됩니다.
- **macOS:** 응용 프로그램 폴더의 LocalKVM을 실행합니다. 손쉬운 사용/입력 모니터링 권한은 이 앱에 부여합니다. 직접 빌드한 ad-hoc 서명 앱은 다시 빌드할 때마다 서명이 바뀌어 권한을 다시 켜야 할 수 있습니다(Developer ID로 서명한 배포본은 그대로 유지됩니다).
- **Windows:** `local-kvm.exe`를 더블클릭합니다. CLI 플래그를 주면 GUI 없이 동작합니다.
- GUI는 같은 실행 파일을 엔진 프로세스로 띄웁니다. Stop을 누르거나 GUI가 종료되면 엔진은 눌린 키/버튼을 해제하고 커서 잠금을 풀고 종료합니다. CLI로 실행했을 때 Ctrl+C나 SIGTERM으로 끝내도 같은 정리를 합니다.
- GUI 없는 빌드: `cargo build --release --no-default-features`

## 동작

각 컴퓨터는 항상 세 상태 중 하나입니다.

| 상태 | GUI 표시 | 의미 |
|---|---|---|
| Local | Connected | 자기 입력은 자기에게 |
| Forwarding | Controlling the other machine | 내 커서가 `edge`를 넘어감: 내 입력을 상대에게 보내고 여기서는 막음 |
| Controlled | Controlled by the other machine | 상대 입력이 여기 주입됨 |

- Local에서 커서가 전체 데스크톱(모든 모니터)의 `edge`에 닿으면 `EnterScreen`을 보내고 Forwarding이 됩니다. 커서는 잠기고(Windows는 화면 중앙에 고정, macOS는 마우스와 커서 연결 해제) 이동량만 보냅니다.
- Controlled 쪽은 주입된 커서를 같은 `edge` 바깥으로 밀면 `LeaveScreen`을 보내 제어권을 돌려줍니다.
- **Controlled 상태에서 그 컴퓨터의 마우스/키보드를 직접 쓰면** 즉시 제어권을 되찾습니다(마우스 3px 이상 이동, 클릭, 키 누름, 스크롤). 상대는 Local로 돌아갑니다.
- 직접 주입한 입력은 로컬 입력으로 오인하지 않습니다. Windows는 OS의 injected 플래그로, macOS는 주입 이벤트에 붙인 표식(`kCGEventSourceUserData`)으로 구분합니다. 그래서 Windows의 커서 주입도 `SetCursorPos` 대신 `SendInput`(절대 좌표)을 씁니다.
- 전환 전에 로컬에서 눌린 키나 버튼의 UP은 막지 않고 통과시킵니다(키가 눌린 채로 남는 것을 방지).
- 클립보드: 커서가 다른 컴퓨터로 넘어갈 때 떠나는 쪽의 클립보드 텍스트를 상대 클립보드에 넣습니다. 텍스트만(최대 1 MiB) 공유하고, 줄바꿈은 OS에 맞게(CRLF/LF) 바꿉니다. 끄려면 `clipboard = false` 또는 GUI의 Clipboard 체크를 해제합니다. 암호화가 없으므로 복사해 둔 비밀번호도 평문으로 전송된다는 점에 주의하세요.
- 긴급 탈출은 Forwarding 중인 컴퓨터의 키보드에서 `Ctrl+Alt+Shift+Q`(Mac은 Control+Option+Shift+Q)입니다. 제어권이 즉시 돌아오고 상대는 눌린 키/버튼을 모두 해제합니다.
- 5초 동안 TCP로 아무것도 오지 않거나 연결이 끊기면 양쪽 모두 Local로 돌아가고 주입한 키/버튼을 해제합니다. 접속하는 쪽은 2초마다 재접속합니다.

## 구조

```
src/
  main.rs            CLI, 권한 확인, 엔진 시작
  config.rs          config.toml + CLI 병합
  peer.rs            대칭 엔진: Local/Forwarding/Controlled 상태 머신 + 네트워크
  protocol.rs        Msg(TCP) / MotionPacket(UDP), postcard 직렬화, TCP 프레이밍(u32 길이, 최대 4 MiB)
  input.rs           Edge, RawEvent, HookHandler, 긴급 탈출 단축키 판정
  keymap.rs          Windows VK <-> macOS keycode 표, 수식키 리맵, 한/영·한자 키
  net.rs             TCP writer(하트비트 포함)
  clipboard.rs       클립보드(텍스트) 공유 워커
  gui.rs             설정 창(egui) + 트레이, 엔진을 자식 프로세스로 실행
  status.rs          GUI용 상태 출력, 종료 시 정리
  platform/windows.rs  SetWindowsHookExW(WH_MOUSE_LL/WH_KEYBOARD_LL), SendInput
  platform/macos.rs    CGEventTapCreate, CGEventCreate*Event + CGEventPost, Accessibility 확인
```

### 프로토콜 (v5)

| 채널 | 메시지 | 내용 |
|---|---|---|
| UDP (양방향) | `MotionPacket` | `session`, `seq: u32`, `dx`, `dy`, `scroll_x`, `scroll_y` |
| TCP | `Hello` | 버전, 세션 ID, 자기 UDP 수신 포트, OS (핸드셰이크) |
| TCP | `Heartbeat` | 1초 idle마다 양방향 |
| TCP | `EnterScreen{ratio}` | 보낸 쪽 커서가 가장자리를 넘음: 받는 쪽이 Controlled |
| TCP | `LeaveScreen{ratio}` | Controlled 쪽이 제어권을 돌려줌 (가장자리 통과 또는 로컬 입력) |
| TCP | `MouseButton{button,down}`, `Key{vk,down}` | 버튼/키 (VK는 Windows 코드, 맥 키는 위치 기준 VK) |
| TCP | `ReleaseAll` | 긴급 해제 |
| TCP | `Clipboard{text}` | 제어권이 떠나는 쪽의 클립보드 텍스트 |
| TCP | `UdpStatus{ok}` | 상대의 UDP가 3초 넘게 안 들어오면 `ok=false`: 상대는 마우스 이동을 TCP로 보냄 |
| TCP | `Motion{dx,dy,scroll_x,scroll_y}` | UDP가 막혔을 때 쓰는 이동 메시지 |
| UDP | `0xFF` 1바이트 | 1초마다 보내는 keepalive. 방화벽/NAT 상태를 열어 두고 UDP 수신 여부 확인에 씀 |

- 받는 쪽은 `seq`가 이전보다 오래된 UDP 패킷과 다른 `session`/다른 IP의 패킷을 버립니다.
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

## macOS 배포본 만들기

`./scripts/bundle-macos.sh`는 유니버설(Apple Silicon + Intel) `dist/LocalKVM.app`과 `dist/LocalKVM-<버전>.dmg`를 만듭니다. 버전은 `Cargo.toml`의 `version`입니다. Intel용 Rust 대상이 처음 한 번 필요합니다.

```
rustup target add x86_64-apple-darwin
```

환경 변수 없이 실행하면 ad-hoc 서명으로 내 Mac에서만 쓸 수 있는 빌드가 됩니다. 다른 사람에게 배포하려면 처음 한 번 준비합니다.

1. Xcode > Settings > Accounts > Manage Certificates에서 **Developer ID Application** 인증서를 만듭니다(팀의 Account Holder만 가능).
2. 공증용 자격 증명을 키체인에 저장합니다(Apple ID의 앱 암호 또는 App Store Connect API 키):
   ```
   xcrun notarytool store-credentials lkvm-notary
   ```

배포본 빌드:

```
SIGN_IDENTITY="Developer ID Application: 이름 (TEAMID)" NOTARY_PROFILE=lkvm-notary ./scripts/bundle-macos.sh
```

앱과 DMG를 Developer ID로 서명(hardened runtime)하고, 공증을 받아 staple합니다. 마지막 줄이 `notarized: ready to distribute`이면 그 DMG를 배포하면 됩니다. 번들 ID(`BUNDLE_ID`, 기본 `kr.bainble.lkvm`)는 첫 배포 이후 바꾸지 마세요. 바뀌면 사용자들의 손쉬운 사용/입력 모니터링 권한이 초기화됩니다.

## 방화벽과 권한

- **기다리는 쪽(`master`)**: TCP와 UDP 24800 수신을 허용합니다.
- **접속하는 쪽(`client`)**: UDP 24801 수신을 허용합니다. 막혀 있어도 마우스 이동이 TCP로 대신 전달되지만(로그에 경고가 나옴) UDP가 더 부드럽습니다.
- Windows 관리자 PowerShell 예시(기다리는 쪽이면 24800 TCP/UDP, 접속하는 쪽이면 24801 UDP):
  ```
  New-NetFirewallRule -DisplayName "local-kvm UDP" -Direction Inbound -Protocol UDP -LocalPort 24801 -Action Allow -Profile Private
  ```
- macOS는 시스템 설정 > 개인정보 보호 및 보안 > **손쉬운 사용**과 **입력 모니터링**에 LocalKVM을 켭니다. 권한이 없으면 실행 시 안내 메시지를 출력하고 종료합니다. "들어오는 연결 허용" 팝업이 뜨면 허용합니다.
- Windows에서 관리자 권한으로 실행된 창(작업 관리자, UAC 창 등)에는 입력이 전달되지 않을 수 있습니다. 필요하면 local-kvm도 관리자로 실행하세요.

## 실행 예시 (CLI)

Mac(IP 192.168.0.10)이 기다리고, Windows가 Mac 화면 오른쪽에 있을 때:

```
./local-kvm --role master --edge right
```

```
local-kvm.exe --role client --peer 192.168.0.10:24800 --edge left
```

설정 파일을 쓰려면 `config.example.toml`을 `config.toml`로 복사합니다(현재 디렉터리의 `config.toml`을 자동으로 읽고, `--config <path>`로 지정할 수도 있습니다). 로그 수준은 `RUST_LOG=debug`로 바꿉니다.

## 키 매핑

서로 OS가 다를 때만 수식키를 바꾸고, **입력을 받는(Controlled) 쪽의 설정**이 적용됩니다. 기본값은 키보드에서 같은 위치끼리 잇는 `Ctrl↔Control`, `Alt↔Option`, `Win↔Command`(좌우는 같은 쪽끼리)이고 양방향으로 같은 표를 씁니다.

- Mac 키보드로 Windows 조작: Mac의 Command가 Windows의 Win 키로, Option이 Alt로, Control이 Ctrl로 입력됩니다.
- Windows 키보드로 Mac 조작: Windows의 Ctrl이 Mac의 Control로, Win 키가 Command로 입력됩니다.
- Command를 Windows Ctrl처럼 쓰고 싶다면 받는 쪽에서 `lctrl = "command"`, `lwin = "control"`로 바꿉니다.

`config.toml`의 `[keymap]` 또는 GUI에서 바꿉니다. 키 표는 US 배열 기준이며 `src/keymap.rs`의 `PAIRS`에서 수정합니다.

한국어 키보드: Windows의 한/영 키(오른쪽 Alt 자리인 경우 포함)는 Mac 쪽 `[keymap] hangul` 설정에 따라 `Control+Space`(기본), Caps Lock, F18 중 하나로 입력되고, 한자 키는 `Option+Return`이 됩니다. Windows 쪽에서 `hangul = "capslock"`이면 Mac의 Caps Lock이 Windows에서 한/영 키가 됩니다.

## 알려진 제한

- 한 번에 두 대만 연결됩니다.
- 모니터가 여러 대면 OS의 디스플레이 배치를 그대로 씁니다. 커서는 내 모니터들 사이를 자유롭게 오가고, 전체 데스크톱의 `edge` 쪽 바깥 끝에서만 상대로 넘어갑니다. 그 끝에 닿은 모니터가 아니면 넘어가지 않습니다. 모니터 배치를 바꾸면 다음 연결 때 반영됩니다.
- 표에 없는 키는 받는 쪽에서 무시합니다. Mac이 입력을 보내는 동안에는 이런 키(fn, 키패드 Enter 등)도 Mac에 입력되지 않습니다.
- Mac의 스크롤은 "자연스러운 스크롤" 설정이 이미 반영된 값을 보냅니다. 방향이 반대로 느껴지면 받는 쪽에서 `invert_scroll_y = true`로 바꿉니다.
- 양쪽 커서가 정확히 동시에 가장자리를 넘으면 둘 다 Controlled가 될 수 있습니다. 아무 쪽 마우스나 움직이면 풀립니다.

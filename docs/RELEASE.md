# 배포 가이드

LocalKVM 새 버전을 만들어 배포하는 방법입니다. 이 문서만 보고 처음부터 끝까지 할 수 있게 적었습니다.

## 고정값

| 항목 | 값 |
|---|---|
| 팀 | CodeLounge Co.,Ltd. |
| 팀 ID | `<TEAM_ID>` |
| 서명 인증서 | `Developer ID Application: CodeLounge Co.,Ltd. (<TEAM_ID>)` |
| 인증서 만료 | 2028-01-04 |
| 공증 Apple ID | `<apple-id>` |
| 공증 프로필 이름 | `lkvm-notary` |
| 번들 ID | `kr.bainble.lkvm` (**절대 바꾸지 말 것**: 바뀌면 사용자들의 손쉬운 사용/입력 모니터링 권한이 초기화됩니다) |

## 새 버전 배포 (준비가 끝난 Mac에서)

1. `Cargo.toml`의 `version`을 올립니다(예: `0.1.0` → `0.2.0`). 숫자와 점만 씁니다(`0.2.0-beta` 같은 표기는 쓰지 않음).
2. 프로젝트 폴더에서 실행합니다:

   ```bash
   SIGN_IDENTITY="Developer ID Application: CodeLounge Co.,Ltd. (<TEAM_ID>)" NOTARY_PROFILE=lkvm-notary ./scripts/bundle-macos.sh
   ```

   빌드와 Apple 공증 두 번(앱, DMG)에 몇 분 걸립니다. 키체인이 개인 키 사용을 물으면 Mac 로그인 비밀번호를 넣고 **항상 허용**을 누릅니다.
3. 마지막 줄이 아래와 같으면 성공입니다:

   ```
   notarized: ready to distribute
   ```

   다른 문구가 나오거나 오류로 멈췄다면 [문제 해결](#문제-해결)을 봅니다.
4. 결과물 `dist/LocalKVM-<버전>.dmg`를 배포합니다.
5. Windows용도 같이 배포한다면 [Windows 빌드](#windows-빌드)를 실행해 `dist/windows/` 폴더를 zip으로 묶어 배포합니다.
6. 버전 태그를 남깁니다(프로토콜 버전이 바뀌었다면 `protocol-vN` 태그도):

   ```bash
   git tag -a v0.2.0 -m "LocalKVM 0.2.0"
   ```

### 배포 전 확인 (선택)

```bash
spctl -a -vv dist/LocalKVM.app
```

```bash
xcrun stapler validate dist/LocalKVM-0.1.0.dmg
```

첫 번째는 `accepted`와 `source=Notarized Developer ID`, 두 번째는 `The validate action worked!`가 나와야 합니다(파일 이름의 버전은 바꿔서 실행).

## 처음 한 번 준비 (새 Mac에서 배포할 때)

### 1. 도구

- Xcode (또는 Command Line Tools)
- Rust: <https://rustup.rs> 로 설치한 뒤 Intel용 대상을 추가합니다:

  ```bash
  rustup target add x86_64-apple-darwin
  ```

### 2. 서명 인증서

발급받은 인증서 파일은 [`certs/developerID_application.cer`](../certs/developerID_application.cer)에 있습니다. 이 파일에는 공개 정보만 들어 있고 **개인 키는 없어서, 이것만으로는 서명할 수 없습니다.** 개인 키는 처음 발급한 Mac의 로그인 키체인에만 있으므로, 다른 Mac에서 배포하려면 그 Mac에서 인증서와 개인 키를 `.p12`로 함께 옮겨 옵니다.

1. 인증서가 있는 Mac에서 **키체인 접근** 앱을 열고 `Developer ID Application: CodeLounge Co.,Ltd.` 항목을 찾습니다(펼쳤을 때 아래에 개인 키가 보여야 합니다).
2. 오른쪽 클릭 > **보내기** > `.p12`로 저장하고 암호를 정합니다.
3. 새 Mac에서 `.p12` 파일을 더블클릭해 로그인 키체인에 넣습니다.
4. 확인합니다. 목록에 `Developer ID Application: CodeLounge Co.,Ltd. (<TEAM_ID>)`가 보이면 됩니다:

   ```bash
   security find-identity -v -p codesigning
   ```

`.p12`는 회사 비밀 저장소 같은 안전한 곳에 백업해 두세요. 잃어버리면 새로 발급해야 합니다.

### 3. 공증 자격 증명

```bash
xcrun notarytool store-credentials lkvm-notary --team-id <TEAM_ID>
```

- `Developer Apple ID:`에 `<apple-id>`을 입력합니다.
- 암호는 Apple ID 로그인 비밀번호가 아니라 **앱 암호**입니다. <https://account.apple.com> > 로그인 및 보안 > 앱 암호에서 만듭니다.
- `Credentials saved to Keychain.`이 나오면 끝입니다.

## 인증서 갱신 또는 새로 발급

Developer ID 인증서는 팀의 **Account Holder**만 만들 수 있습니다. Account Holder가 아닌 계정으로 Xcode에서 만들려고 하면 "This operation can only be performed by the Account Holder" 오류가 납니다.

1. 배포할 Mac에서 인증서 요청 파일(CSR)을 만듭니다: **키체인 접근** > 메뉴 **키체인 접근** > **인증서 지원** > **인증 기관에서 인증서 요청...** > 이메일 입력, "디스크에 저장됨" 선택. 개인 키는 이때 그 Mac 키체인에 생깁니다.
2. Account Holder가 <https://developer.apple.com/account/resources/certificates> 에서 **+** > **Developer ID Application** (G2 Sub-CA) > CSR 업로드 > `.cer` 내려받기.
3. 배포할 Mac에서 `.cer`를 더블클릭해 설치하고 `security find-identity -v -p codesigning`으로 확인합니다.

새 인증서도 같은 팀이면 `SIGN_IDENTITY` 문자열이 그대로라 배포 명령은 바뀌지 않습니다.

## DMG 창 꾸미기

DMG를 열면 나오는 창(배경, 아이콘 위치)은 `assets/dmg/`에 있는 파일로 정해집니다. `bundle-macos.sh`가 `scripts/make-dmg.sh`로 이 파일들을 DMG에 넣으며, 이때 Finder는 쓰지 않습니다.

- **배경 그림만 바꿀 때:** `scripts/make-dmg-background.swift`를 고친 뒤 `swift scripts/make-dmg-background.swift`를 실행합니다.
- **아이콘 위치나 창 크기를 바꿀 때:** `scripts/make-dmg-layout.sh` 맨 위의 값(배경 그림의 위치와 같게)을 고친 뒤 `./scripts/make-dmg-layout.sh dist/LocalKVM.app`을 실행합니다. 처음 실행할 때 Finder 자동화를 허용할지 묻습니다. 새 `assets/dmg/DS_Store`가 저장되면 커밋하세요.
- 볼륨 이름 `Local KVM`, 앱 이름 `LocalKVM.app`, `.background/background.tiff` 경로는 저장된 레이아웃이 가리키므로 바꾸지 않습니다.

## Windows 빌드

Mac에서 Windows용 exe를 만듭니다(처음 한 번 `brew install mingw-w64`, `rustup target add x86_64-pc-windows-gnu`).

```bash
./scripts/build-windows.sh
```

결과물은 `dist/windows/local-kvm.exe`입니다. 코드 서명을 하지 않으므로 사용자는 처음 실행할 때 SmartScreen 창에서 **추가 정보** > **실행**을 눌러야 합니다.

## 문제 해결

| 증상 | 원인과 해결 |
|---|---|
| `missing Rust target x86_64-apple-darwin` | `rustup target add x86_64-apple-darwin` 실행 |
| `rustup: command not found` | Rust를 rustup으로 설치 (<https://rustup.rs>) |
| `... : no identity found` | 서명 인증서가 키체인에 없음. [서명 인증서](#2-서명-인증서) 참고. `SIGN_IDENTITY` 문자열 오타도 확인 |
| `errSecInternalComponent` | 키체인이 개인 키 사용을 막음. 터미널 앱에서 직접 실행해 뜨는 창에서 **항상 허용**, 또는 키체인 잠금 해제 |
| `notarization of ... failed` | 스크립트가 Apple의 공증 로그를 출력하고 멈춤. 로그의 `issues` 항목을 확인. 이때 `dist/`에는 DMG가 남지 않음 |
| `HTTP status code: 403 ... team ID` | 공증 자격 증명 저장 시 팀 ID가 틀림. `--team-id <TEAM_ID>`로 다시 저장 |
| `WARNING: signed, NOT notarized` | `NOTARY_PROFILE`을 빠뜨림. 이 DMG는 배포하면 안 됨 |
| `ad-hoc: local use only` | `SIGN_IDENTITY`를 빠뜨림. 이 DMG는 이 Mac에서만 동작 |
| 디스크 공간 부족으로 빌드 실패 | `cargo clean`으로 `target/` 정리 (빌드 결과물만 지워짐) |

# macOS 배포 (Developer ID 서명 + 공증 + DMG)

## 의도
개발자가 아닌 사람도 받아서 바로 설치하고 실행할 수 있게 한다. 지금 앱은 ad-hoc 서명이라 다른 Mac에서는 Gatekeeper가 막고, 다시 빌드할 때마다 서명이 바뀌어 손쉬운 사용 권한을 다시 켜야 한다.

## 목표
- arm64 + x86_64 유니버설 `LocalKVM.app`
- Developer ID Application 서명, hardened runtime, 보안 타임스탬프
- 앱과 DMG 모두 공증 + staple
- 결과물: `dist/LocalKVM-<버전>.dmg` (앱 + 응용 프로그램 폴더 바로가기)
- 버전은 `Cargo.toml`에서 가져옴
- README: 설치, 첫 실행 권한, Windows SmartScreen 안내

## 하지 않는 것
자동 업데이트, 앱 아이콘, UI 개편, Mac App Store(샌드박스에서는 입력 가로채기·주입 불가), Windows 서명(사용자가 SmartScreen 경고를 허용하는 것으로 결정).

## 제약
- Developer ID 인증서와 notarytool 자격 증명은 사용자가 직접 만든다(계정 권한·비밀번호 필요).
- CGEventTap/CGEventPost는 entitlement 없이 TCC(손쉬운 사용, 입력 모니터링)만으로 동작하므로 entitlement 파일은 두지 않는다.
- 배포 후 번들 ID가 바뀌면 사용자 권한이 초기화된다.

## 방법 (검토한 것)
- **bundle-macos.sh 확장 (선택)**: 현재 구조 그대로, 단계 하나하나를 제어 가능.
- Xcode 프로젝트로 감싸기: Rust 바이너리에 얻는 것 없이 복잡해짐.
- cargo-bundle 등: 의존성 추가, 서명·공증 제어가 더 어려움.

## 결정된 것
- 서명 신원과 공증 프로필은 환경 변수로 받는다(`SIGN_IDENTITY`, `NOTARY_PROFILE`). 없으면 ad-hoc 서명 + 공증 생략으로 지금처럼 로컬 빌드만 한다.
- 번들 ID는 스크립트 상단 변수(`BUNDLE_ID`, 기본 `kr.bainble.lkvm`, 사용자가 확정). 첫 배포 후에는 바꾸지 않는다.

## 빌더 몫
스크립트 세부 구조, DMG 레이아웃.

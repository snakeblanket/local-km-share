//! Every user-visible GUI string, in Korean and English.

use crate::config::Language;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lang {
    Ko,
    En,
}

/// `Ko` for a Korean locale ("ko", "ko-KR", "ko_KR"), else `En`.
pub fn lang_from_locale(locale: Option<&str>) -> Lang {
    match locale {
        Some(l) if l.to_ascii_lowercase().starts_with("ko") => Lang::Ko,
        _ => Lang::En,
    }
}

/// The language to show: the user's choice, or the system's for `Language::System`.
pub fn resolve(pref: Language, system: Option<&str>) -> Lang {
    match pref {
        Language::System => lang_from_locale(system),
        Language::Ko => Lang::Ko,
        Language::En => Lang::En,
    }
}

/// `resolve` with the OS locale.
pub fn current(pref: Language) -> Lang {
    resolve(pref, sys_locale::get_locale().as_deref())
}

/// Replaces `{name}` in `s`.
pub fn fill(s: &str, name: &str) -> String {
    s.replace("{name}", name)
}

/// Maps an engine pairing error (`PairResult.error`, `PairingModeOff.reason`) to its text.
pub fn pair_error(code: &str) -> T {
    match code {
        "wrong_code" => T::ErrWrongCode,
        "too_many_attempts" => T::ErrTooMany,
        "rejected" => T::ErrRejected,
        "unreachable" => T::ErrUnreachable,
        "timeout" => T::ErrTimeout,
        "cancelled" => T::ErrCancelled,
        "version" => T::ErrVersion,
        _ => T::ErrFailed,
    }
}

/// Maps a file transfer failure (`FileState::Failed.reason`) to its text.
pub fn file_error(reason: &str) -> T {
    match reason {
        "busy" => T::FileFailBusy,
        "too_large" => T::FileFailTooLarge,
        "unreadable" => T::FileFailUnreadable,
        "links" => T::FileFailLinks,
        "not_connected" => T::FileFailNotConnected,
        "paused" => T::FileFailPaused,
        "cancelled" => T::FileFailCancelled,
        "disk" => T::FileFailDisk,
        "timeout" => T::FileFailTimeout,
        "too_many" => T::FileFailTooMany,
        "invalid" => T::FileFailInvalid,
        "peer_paused" => T::FileFailPeerPaused,
        "partial" => T::FileFailPartial,
        "clip_too_large" => T::FileFailClipTooLarge,
        _ => T::FileFailed,
    }
}

/// Defines `T`, `T::ALL` and `T::s` from one table, so every key has both texts.
macro_rules! tr {
    ($($key:ident => ($ko:expr, $en:expr)),* $(,)?) => {
        /// A text key.
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        pub enum T {
            $($key),*
        }

        impl T {
            pub const ALL: &'static [T] = &[$(T::$key),*];

            pub fn s(self, lang: Lang) -> &'static str {
                match self {
                    $(T::$key => match lang {
                        Lang::Ko => $ko,
                        Lang::En => $en,
                    }),*
                }
            }
        }
    };
}

tr! {
    ServiceMode => ("관리자 권한 창과 잠금 화면에서도 조작", "Also control admin windows and the lock screen"),
    ServiceWaiting => ("서비스를 기다리는 중: {name}", "Waiting for the service: {name}"),
    ServiceFallback => (
        "서비스를 사용할 수 없어 일반 권한으로 동작 중: {name}",
        "Running without administrator rights, the service cannot be used: {name}"
    ),
    StepOf => ("{name} / 4", "{name} / 4"),
    StepPermissions => ("권한", "Permissions"),
    StepFind => ("기기 찾기", "Find device"),
    StepCode => ("연결 코드", "Connection code"),
    PermTitle => ("입력 권한 켜기", "Turn on input permissions"),
    PermAccessibility => ("손쉬운 사용", "Accessibility"),
    PermInput => ("입력 모니터링", "Input Monitoring"),
    PermNetwork => ("로컬 네트워크", "Local Network"),
    PermOpen => ("설정 열기", "Open Settings"),
    PermAuto => ("켜는 즉시 자동으로 확인돼요", "Checked automatically as soon as it's on"),
    PermNetworkNote => ("다음 단계에서 묻는 창이 뜨면 허용을 눌러 주세요", "When asked in the next step, click Allow"),
    PermWindowsTitle => ("방화벽 허용 안내", "Allow through the firewall"),
    PermWindowsBody => (
        "곧 Windows가 \"액세스 허용\" 창을 띄우면 개인 네트워크에 체크하고 허용을 눌러 주세요.",
        "Windows will soon ask to \"Allow access\". Check Private networks and click Allow."
    ),
    FindTitle => ("연결할 컴퓨터", "Computer to connect"),
    FindSub => (
        "상대 컴퓨터에서도 Local KVM을 켜고 이 화면을 열어 두세요",
        "Open Local KVM on the other computer and keep this screen open there too"
    ),
    ThisDevice => ("이 컴퓨터: {name}", "This computer: {name}"),
    ManualAddr => ("주소 직접 입력", "Enter address manually"),
    ManualAddrHint => ("IP 주소 (예: 192.168.0.12)", "IP address (e.g. 192.168.0.12)"),
    ManualAddrBad => ("IP 주소 형식이 아니에요", "That isn't an IP address"),
    Connect => ("연결", "Connect"),
    NoDevicesYet => (
        "아직 찾은 컴퓨터가 없어요. 같은 Wi-Fi(네트워크)인지, 상대 앱이 켜져 있는지 확인하세요.",
        "No computers found yet. Check you're on the same Wi-Fi (network) and the other app is running."
    ),
    CodeTitle => ("{name}에 뜬 코드 입력", "Enter the code shown on {name}"),
    CodeSub => (
        "이 코드로 상대 컴퓨터가 맞는지 확인한 뒤 암호화 연결을 만들어요",
        "This code confirms it's the right computer before an encrypted connection is set up"
    ),
    ShowCodeTitle => ("{name}에서 이 코드를 입력하세요", "Enter this code on {name}"),
    LayoutTitle => ("{name}는 어디에 있나요?", "Where is {name}?"),
    LayoutSub => ("끌어서 놓으면 {name}에도 자동으로 맞춰져요", "Drag and drop; {name} is updated to match"),
    Done => ("완료", "Done"),
    Next => ("다음", "Next"),
    Back => ("뒤로", "Back"),
    Cancel => ("취소", "Cancel"),
    DoneHint => (
        "이제 마우스를 그쪽 화면 끝으로 밀어 보세요. 메뉴 막대 아이콘에서 언제든 설정을 열 수 있어요.",
        "Now push the mouse past that screen edge. Open settings any time from the menu bar icon."
    ),
    ErrWrongCode => ("코드가 맞지 않아요. 다시 입력하세요.", "That code is wrong. Enter it again."),
    PeerWrongCode => ("상대 컴퓨터에서 코드를 잘못 입력했어요", "The other computer entered a wrong code"),
    ErrTooMany => (
        "코드를 여러 번 틀려서 요청이 끝났어요. 다시 시도하세요.",
        "Too many wrong codes ended the request. Try again."
    ),
    ErrRejected => (
        "{name}에서 '새 기기 연결'이 열려 있지 않아요. 상대 컴퓨터에서 Local KVM을 열고 '새 기기 연결'을 눌러 주세요.",
        "\"New device\" isn't open on {name}. Open Local KVM there and click \"Connect a new device\"."
    ),
    ErrUnreachable => (
        "{name}에 연결할 수 없어요. 같은 네트워크인지, 앱이 켜져 있는지 확인하세요.",
        "Can't reach {name}. Check it's on the same network and the app is running."
    ),
    ErrTimeout => ("시간이 지나 요청이 끝났어요. 다시 시도하세요.", "The request timed out. Try again."),
    ErrCancelled => ("연결 요청이 취소됐어요.", "The connection request was cancelled."),
    ErrVersion => (
        "두 컴퓨터의 Local KVM 버전이 달라요. 둘 다 최신 버전으로 업데이트하세요.",
        "The two computers run different Local KVM versions. Update both to the latest."
    ),
    ErrFailed => ("연결하지 못했어요. 다시 시도하세요.", "Couldn't connect. Try again."),
    Retry => ("다시 시도", "Try again"),
    ConfirmReplace => ("기존 {name} 연결을 해제하고 바꿀까요?", "Disconnect {name} and switch to the new device?"),
    ConfirmUnpair => (
        "{name}와의 연결을 해제할까요? 다시 쓰려면 연결 코드를 다시 입력해야 해요.",
        "Disconnect from {name}? To use it again you'll need to enter a connection code."
    ),
    StSearching => ("연결된 기기 없음", "No device connected"),
    StConnecting => ("연결 중…", "Connecting…"),
    StConnected => ("연결됨 · 암호화", "Connected · encrypted"),
    StForwarding => ("{name} 조작 중", "Controlling {name}"),
    StControlled => ("{name}이(가) 조작 중", "{name} is in control"),
    StPaused => ("일시 정지됨", "Paused"),
    StNeedsRepair => ("다시 연결 필요", "Reconnect needed"),
    StStopped => ("엔진 멈춤", "Engine stopped"),
    SlowConnecting => (
        "연결이 오래 걸리면 상대 컴퓨터가 켜져 있는지 확인하세요. 상대 앱을 다시 설치했다면 [다시 연결]을 누르세요.",
        "Taking long? Check the other computer is on. If its app was reinstalled, click [Reconnect]."
    ),
    Repair => ("다시 연결…", "Reconnect…"),
    MenuSharing => ("공유 켜기", "Sharing on"),
    MenuClipboard => ("클립보드 공유 (텍스트·서식·이미지·파일)", "Share clipboard (text, formatting, images, files)"),
    MenuSettings => ("설정…", "Settings…"),
    MenuQuit => ("종료", "Quit"),
    TabLayout => ("배치", "Layout"),
    TabKeyboard => ("키보드·마우스", "Keyboard & mouse"),
    TabGeneral => ("일반", "General"),
    TabTrouble => ("문제 해결", "Troubleshooting"),
    Unpair => ("연결 해제", "Disconnect"),
    NewDevice => ("새 기기 연결", "Connect a new device"),
    OtherDevice => ("다른 기기 연결", "Connect another device"),
    DeviceName => ("이 컴퓨터 이름", "This computer's name"),
    LaunchAtLogin => ("로그인 시 자동 실행", "Open at login"),
    Language => ("언어", "Language"),
    LangSystem => ("시스템 설정 따름", "Follow system"),
    InvertScroll => ("스크롤 방향 반대로", "Reverse scrolling"),
    ScrollHorizontal => ("가로", "Horizontal"),
    ScrollVertical => ("세로", "Vertical"),
    EdgeInset => ("가장자리 여백(px)", "Edge margin (px)"),
    ModKeys => ("수식 키 (Windows ↔ Mac)", "Modifier keys (Windows ↔ Mac)"),
    ModKeysSub => ("두 컴퓨터의 OS가 다를 때만 쓰여요", "Used only when the two computers run different OSes"),
    HangulKey => ("한/영 키", "Korean/English key"),
    ModLeft => ("왼쪽 {name}", "Left {name}"),
    ModRight => ("오른쪽 {name}", "Right {name}"),
    ResetDefaults => ("기본값으로", "Reset to defaults"),
    LogCopy => ("로그 복사", "Copy log"),
    RestartEngine => ("엔진 다시 시작", "Restart engine"),
    FirewallFix => ("방화벽 자동 설정", "Set up firewall"),
    FirewallDone => ("방화벽 규칙을 추가했어요", "Firewall rule added"),
    CheckUpdates => ("업데이트 확인", "Check for updates"),
    CheckNow => ("지금 확인", "Check now"),
    CheckingUpdate => ("확인하는 중…", "Checking…"),
    UpToDate => ("최신 버전이에요 ({name})", "You have the latest version ({name})"),
    CheckFailed => (
        "확인하지 못했어요. 인터넷 연결을 확인해 보세요",
        "Could not check. Check your internet connection"
    ),
    EdgeCrossing => ("가장자리로 넘기기", "Switch at the screen edge"),
    EdgeCrossingHint => (
        "끄면 화면 끝으로 밀어도 넘어가지 않아요. 전환 단축키로만 넘어가요.",
        "When off, pushing the cursor to the edge does nothing; only the switch hotkey moves control."
    ),
    SwitchHotkey => ("전환 단축키", "Switch hotkey"),
    HotkeyPress => ("바꿀 키 조합을 누르세요 (Esc: 취소)", "Press the new key combination (Esc: cancel)"),
    HotkeyOff => ("사용 안 함", "Off"),
    HotkeyTurnOff => ("끄기", "Turn off"),
    HotkeyDefault => ("기본값", "Default"),
    HotkeyCancel => ("취소", "Cancel"),
    HotkeyNeedsModifier => (
        "Ctrl, Alt, Shift 중 하나 이상과 함께 누르세요",
        "Hold Ctrl, Alt or Shift together with the key"
    ),
    HotkeyBadKey => (
        "A–Z, 0–9, F1–F12 중에서 고르세요",
        "Use a letter, a digit or F1 to F12"
    ),
    UpdateAvailable => ("새 버전이 있어요: {name}", "A new version is available: {name}"),
    Download => ("다운로드", "Download"),
    MenuUpdate => ("업데이트 있음: {name}…", "Update available: {name}…"),
    MenuInstall => ("업데이트하고 다시 시작: {name}…", "Update and restart: {name}…"),
    UpdateNow => ("지금 업데이트 (다시 시작)", "Update now (restarts)"),
    UpdateDownloading => ("업데이트를 내려받는 중…", "Downloading the update…"),
    UpdateInstalling => ("설치하는 중…", "Installing…"),
    MenuSendFile => ("파일 보내기…", "Send files…"),
    MenuSendFolder => ("폴더 보내기…", "Send folder…"),
    MenuSecureAttention => ("상대 컴퓨터에 Ctrl+Alt+Del 보내기", "Send Ctrl+Alt+Del to the other computer"),
    MenuCancelTransfer => ("전송 취소", "Cancel transfer"),
    MenuShowReceived => ("받은 파일 보기", "Show received file"),
    FileSending => ("보내는 중: {name}", "Sending: {name}"),
    FileReceiving => ("받는 중: {name}", "Receiving: {name}"),
    FileSendingN => ("보내는 중 {i}/{n}: {name}", "Sending {i}/{n}: {name}"),
    FileReceivingN => ("받는 중 {i}/{n}: {name}", "Receiving {i}/{n}: {name}"),
    FileFolderOf => ("{name} ({n}개)", "{name} ({n} files)"),
    FileAndMore => ("{name} 외 {n}개", "{name} and {n} more"),
    FilePartial => ("{name} ({ok}/{n}개, {failed}개 실패)", "{name} ({ok} of {n} files, {failed} failed)"),
    FileSent => ("보냈어요: {name}", "Sent: {name}"),
    FileReceived => ("받았어요: {name}", "Received: {name}"),
    FileSendFailed => ("보내지 못함: {name}", "Not sent: {name}"),
    FileReceiveFailed => ("받지 못함: {name}", "Not received: {name}"),
    FileFailBusy => ("다른 파일을 주고받는 중이에요", "Another transfer is still going on"),
    FileFailTooLarge => ("파일이 너무 커요 (최대 256MB)", "The file is too large (256 MB at most)"),
    FileFailUnreadable => ("파일을 읽을 수 없어요", "The file can't be read"),
    FileFailLinks => (
        "심볼릭 링크나 특수 파일이 들어 있어 끌어다 놓을 수 없어요",
        "It contains symbolic links or special files, which can't be dragged across"
    ),
    FileFailNotConnected => ("연결된 기기가 없어요", "No device is connected"),
    FileFailPaused => ("일시 중지 중이에요", "Sharing is paused"),
    FileFailCancelled => ("취소되었어요", "Cancelled"),
    FileFailDisk => ("저장하지 못했어요", "Couldn't save it"),
    FileFailTimeout => ("응답이 없어요", "No answer"),
    FileFailTooMany => ("파일이 너무 많아요 (최대 5,000개 · 2GB)", "Too many files (5,000 files or 2 GB at most)"),
    FileFailPeerPaused => ("상대 컴퓨터가 일시 중지 중이에요", "The other computer has paused sharing"),
    FileFailPartial => ("일부 파일은 받지 못했어요", "Some files did not arrive"),
    ClipSendFailed => ("복사한 파일을 보내지 못했어요", "Couldn't send the copied files"),
    ClipReceiveFailed => ("복사한 파일을 받지 못했어요", "Couldn't receive the copied files"),
    FileFailClipTooLarge => (
        "클립보드로 넘기기에는 커요 (최대 100MB, 1,000개) · '파일 보내기…'를 쓰세요",
        "Too big for the clipboard (100 MB, 1,000 files at most). Use Send files…"
    ),
    FileFailInvalid => ("받을 수 없는 구성이에요", "The other side sent something invalid"),
    FileFailed => ("전송에 실패했어요", "The transfer failed"),
    FirewallFailed => ("방화벽 규칙을 추가하지 못했어요", "Couldn't add the firewall rule"),
    OpenPermissions => ("권한 설정 열기", "Open permission settings"),
    DeviceId => ("기기 ID", "Device ID"),
    EngineFailed => ("엔진이 계속 멈춰요. 아래 로그를 확인하세요.", "The engine keeps stopping. Check the log below."),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Language;
    use Lang::{En, Ko};

    #[test]
    fn every_key_has_both_texts() {
        for &t in T::ALL {
            assert!(!t.s(Ko).is_empty() && !t.s(En).is_empty(), "{t:?}");
            assert_eq!(t.s(Ko).contains("{name}"), t.s(En).contains("{name}"), "{t:?}");
        }
    }

    #[test]
    fn locale_mapping() {
        assert_eq!(lang_from_locale(Some("ko-KR")), Ko);
        assert_eq!(lang_from_locale(Some("ko")), Ko);
        assert_eq!(lang_from_locale(Some("en-US")), En);
        assert_eq!(lang_from_locale(None), En);
        assert_eq!(resolve(Language::En, Some("ko-KR")), En);
        assert_eq!(resolve(Language::Ko, Some("en-US")), Ko);
        assert_eq!(resolve(Language::System, Some("ko-KR")), Ko);
        assert_eq!(resolve(Language::System, None), En);
    }

    #[test]
    fn pair_errors_mapped() {
        let all =
            ["wrong_code", "too_many_attempts", "rejected", "unreachable", "timeout", "cancelled", "version", "failed"];
        let keys: Vec<T> = all.iter().map(|e| pair_error(e)).collect();
        for (i, a) in keys.iter().enumerate() {
            for b in &keys[i + 1..] {
                assert_ne!(a, b);
            }
        }
        assert_eq!(pair_error("wrong_code"), T::ErrWrongCode);
        assert_eq!(pair_error("too_many_attempts"), T::ErrTooMany);
        assert_eq!(pair_error("failed"), T::ErrFailed);
        assert_eq!(pair_error("zzz"), T::ErrFailed);
    }

    #[test]
    fn dragged_links_have_a_reason_of_their_own() {
        assert_eq!(file_error("links"), T::FileFailLinks);
    }

    #[test]
    fn fill_replaces_name() {
        assert_eq!(fill(T::CodeTitle.s(Ko), "맥북"), "맥북에 뜬 코드 입력");
        assert_eq!(fill("no placeholder", "x"), "no placeholder");
    }
}

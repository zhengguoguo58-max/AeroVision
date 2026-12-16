namespace FreefallUI;

public sealed class UiStrings
{
    public required string AppSubtitle { get; init; }
    public required string StatusStopped { get; init; }
    public required string StatusRunning { get; init; }
    public required string StatusListening { get; init; }
    public required string StatusTranscribing { get; init; }
    public required string StatusThinking { get; init; }
    public required string StatusSpeaking { get; init; }
    public required string StatusReady { get; init; }
    public required string StatusNotice { get; init; }

    public required string BtnStart { get; init; }
    public required string BtnStop { get; init; }
    public required string BtnClear { get; init; }
    public required string BtnSaveKey { get; init; }
    public required string BtnSaveConfig { get; init; }

    public required string SecMode { get; init; }
    public required string ModeDryRun { get; init; }
    public required string ModeDryRunTip { get; init; }
    public required string ModeBackground { get; init; }
    public required string ModeBackgroundTip { get; init; }
    public required string ModeDrive { get; init; }
    public required string ModeDriveTip { get; init; }
    public required string TargetPlaceholder { get; init; }
    public required string TargetTooltip { get; init; }

    public required string SecVoice { get; init; }
    public required string ToggleBorderTitle { get; init; }
    public required string ToggleBorderSub { get; init; }
    public required string ToggleIslandTitle { get; init; }
    public required string ToggleIslandSub { get; init; }
    public required string ToggleWhisperTitle { get; init; }
    public required string ToggleWhisperSub { get; init; }
    public required string ToggleSpeakTitle { get; init; }
    public required string ToggleSpeakSub { get; init; }
    public required string VoiceLabel { get; init; }
    public required string[] VoiceNames { get; init; }

    public required string SecModel { get; init; }
    public required string KeyChecking { get; init; }
    public required string KeySaved { get; init; }
    public required string KeyMissing { get; init; }
    public required string KeyNoClient { get; init; }
    public required string KeyUnknown { get; init; }
    public required string ProviderPlaceholder { get; init; }
    public required string BaseUrlPlaceholder { get; init; }
    public required string ApiKeyTooltip { get; init; }

    public required string FeedTitle { get; init; }
    public required string HintTalk { get; init; }
    public required string HintMute { get; init; }
    public required string HintStop { get; init; }
    public required string FooterText { get; init; }

    public required string RoleUser { get; init; }
    public required string RoleAssistant { get; init; }
    public required string RoleError { get; init; }
    public required string RoleSystem { get; init; }

    public required string MsgReady { get; init; }
    public required string MsgStarted { get; init; }
    public required string MsgExited { get; init; }
    public required string MsgConfigSaved { get; init; }
    public required string MsgKeyEmpty { get; init; }
    public required string MsgKeySavedOk { get; init; }
    public required string MsgKeySaveFail { get; init; }
}

public static class Localization
{
    public static readonly (string Code, string Label)[] Languages =
    [
        ("zh-CN", "简体中文"),
        ("zh-TW", "繁體中文"),
        ("en", "English"),
        ("ko", "한국어"),
        ("ja", "日本語"),
    ];

    public static UiStrings Get(string code) => code switch
    {
        "zh-TW" => ZhTw,
        "en" => En,
        "ko" => Ko,
        "ja" => Ja,
        _ => ZhCn,
    };

    private static readonly UiStrings ZhCn = new()
    {
        AppSubtitle = "液态玻璃 · 语音与看屏助手",
        StatusStopped = "已停止",
        StatusRunning = "运行中 · 按住 Ctrl+Space",
        StatusListening = "正在聆听...",
        StatusTranscribing = "正在转写...",
        StatusThinking = "思考中...",
        StatusSpeaking = "正在朗读",
        StatusReady = "就绪 · 按住 Ctrl+Space",
        StatusNotice = "提示",
        BtnStart = "启动 AeroVision",
        BtnStop = "停止运行",
        BtnClear = "清空",
        BtnSaveKey = "保存密钥",
        BtnSaveConfig = "保存模型与地址",
        SecMode = "运行模式",
        ModeDryRun = "仅演练",
        ModeDryRunTip = "只观察屏幕并回复，不实际点击键盘鼠标",
        ModeBackground = "后台操作",
        ModeBackgroundTip = "在后台静默操控目标应用，不抢鼠标焦点",
        ModeDrive = "接管操作",
        ModeDriveTip = "允许直接操作键鼠完成任务（启动需确认）",
        TargetPlaceholder = "目标应用（留空全屏，如记事本 notepad）",
        TargetTooltip = "留空为全屏；填入进程名如 notepad 则仅捕获并操作该应用",
        SecVoice = "交互与语音",
        ToggleBorderTitle = "隐藏录屏黄框",
        ToggleBorderSub = "关闭 Win11 屏幕四周录制提示边框",
        ToggleIslandTitle = "顶部灵动岛",
        ToggleIslandSub = "液态玻璃 · 满帧高刷 · 防截屏穿透",
        ToggleWhisperTitle = "本地语音识别",
        ToggleWhisperSub = "12 线程无黑框后台极速识别",
        ToggleSpeakTitle = "神经网络自然朗读",
        ToggleSpeakSub = "分句秒播 · 单按 Esc 立刻静音",
        VoiceLabel = "朗读音色",
        VoiceNames = ["晓晓 · 自然女声", "云希 · 阳光男声", "晓伊 · 清甜女声", "云健 · 沉稳男声", "系统离线语音"],
        SecModel = "模型与密钥",
        KeyChecking = "密钥检测中...",
        KeySaved = "● 凭据管理器已存密钥",
        KeyMissing = "○ 尚未保存中转站密钥",
        KeyNoClient = "未找到客户端",
        KeyUnknown = "状态未知",
        ProviderPlaceholder = "服务商与模型名称",
        BaseUrlPlaceholder = "接口地址（到 /v1）",
        ApiKeyTooltip = "输入 API 密钥，仅安全保存在 Windows 凭据管理器",
        FeedTitle = "实时语音与回复",
        HintTalk = "按住说话",
        HintMute = "静音",
        HintStop = "急停",
        FooterText = "AeroVision Windows 桌面端 · 开源许可",
        RoleUser = "你",
        RoleAssistant = "AeroVision",
        RoleError = "提示",
        RoleSystem = "系统",
        MsgReady = "就绪：点击右上角「启动 AeroVision」，随后随时按住 Ctrl+Space 说话。",
        MsgStarted = "已启动（模式：{0}）",
        MsgExited = "会话已结束（后台服务已自动安全回收）。",
        MsgConfigSaved = "配置已保存（不含密钥）。",
        MsgKeyEmpty = "请先输入 API 密钥。",
        MsgKeySavedOk = "API 密钥已安全存入 Windows 凭据管理器。",
        MsgKeySaveFail = "保存密钥失败，请检查系统凭据权限。",
    };

    private static readonly UiStrings ZhTw = new()
    {
        AppSubtitle = "液態玻璃 · 語音與看屏助手",
        StatusStopped = "已停止",
        StatusRunning = "執行中 · 按住 Ctrl+Space",
        StatusListening = "正在聆聽...",
        StatusTranscribing = "正在轉寫...",
        StatusThinking = "思考中...",
        StatusSpeaking = "正在朗讀",
        StatusReady = "就緒 · 按住 Ctrl+Space",
        StatusNotice = "提示",
        BtnStart = "啟動 AeroVision",
        BtnStop = "停止執行",
        BtnClear = "清空",
        BtnSaveKey = "儲存金鑰",
        BtnSaveConfig = "儲存模型與位址",
        SecMode = "執行模式",
        ModeDryRun = "僅演練",
        ModeDryRunTip = "僅觀察螢幕並回覆，不實際點擊鍵鼠",
        ModeBackground = "背景操作",
        ModeBackgroundTip = "於背景靜默操控目標程式，不搶滑鼠焦點",
        ModeDrive = "接管操作",
        ModeDriveTip = "允許直接操作鍵鼠完成任務（啟動需確認）",
        TargetPlaceholder = "目標應用（留空全螢幕，如 notepad）",
        TargetTooltip = "留空為全螢幕；填入程序名如 notepad 則僅擷取並操作該應用",
        SecVoice = "互動與語音",
        ToggleBorderTitle = "隱藏錄影黃框",
        ToggleBorderSub = "關閉 Win11 螢幕四周錄製提示邊框",
        ToggleIslandTitle = "頂部動態島",
        ToggleIslandSub = "液態玻璃 · 滿幀高刷 · 防截圖穿透",
        ToggleWhisperTitle = "本機語音辨識",
        ToggleWhisperSub = "12 執行緒無黑框背景極速辨識",
        ToggleSpeakTitle = "神經網路自然朗讀",
        ToggleSpeakSub = "分句秒播 · 單按 Esc 立刻靜音",
        VoiceLabel = "朗讀音色",
        VoiceNames = ["曉曉 · 自然女聲", "雲希 · 陽光男聲", "曉伊 · 清甜女聲", "雲健 · 沉穩男聲", "系統離線語音"],
        SecModel = "模型與金鑰",
        KeyChecking = "金鑰偵測中...",
        KeySaved = "● 認證管理員已存金鑰",
        KeyMissing = "○ 尚未儲存中繼站金鑰",
        KeyNoClient = "找不到用戶端",
        KeyUnknown = "狀態未知",
        ProviderPlaceholder = "服務商與模型名稱",
        BaseUrlPlaceholder = "介面位址（至 /v1）",
        ApiKeyTooltip = "輸入 API 金鑰，僅安全儲存於 Windows 認證管理員",
        FeedTitle = "即時語音與回覆",
        HintTalk = "按住說話",
        HintMute = "靜音",
        HintStop = "急停",
        FooterText = "AeroVision Windows 桌面端 · 開源授權",
        RoleUser = "你",
        RoleAssistant = "AeroVision",
        RoleError = "提示",
        RoleSystem = "系統",
        MsgReady = "就緒：點擊右上角「啟動 AeroVision」，隨時按住 Ctrl+Space 說話。",
        MsgStarted = "已啟動（模式：{0}）",
        MsgExited = "工作階段已結束（背景服務已自動回收）。",
        MsgConfigSaved = "設定已儲存（不含金鑰）。",
        MsgKeyEmpty = "請先輸入 API 金鑰。",
        MsgKeySavedOk = "API 金鑰已安全存入 Windows 認證管理員。",
        MsgKeySaveFail = "儲存金鑰失敗，請檢查系統權限。",
    };

    private static readonly UiStrings En = new()
    {
        AppSubtitle = "Liquid Glass · Voice & Screen Companion",
        StatusStopped = "Stopped",
        StatusRunning = "Running · Hold Ctrl+Space",
        StatusListening = "Listening...",
        StatusTranscribing = "Transcribing...",
        StatusThinking = "Thinking...",
        StatusSpeaking = "Speaking",
        StatusReady = "Ready · Hold Ctrl+Space",
        StatusNotice = "Notice",
        BtnStart = "Start AeroVision",
        BtnStop = "Stop",
        BtnClear = "Clear",
        BtnSaveKey = "Save Key",
        BtnSaveConfig = "Save Model & Endpoint",
        SecMode = "Operation Mode",
        ModeDryRun = "Dry-run",
        ModeDryRunTip = "Observe screen and reply without sending clicks or keys",
        ModeBackground = "Background",
        ModeBackgroundTip = "Operate target app quietly in background without moving cursor",
        ModeDrive = "Drive",
        ModeDriveTip = "Allow direct mouse & keyboard control (requires confirmation)",
        TargetPlaceholder = "Target app (blank = full screen, e.g. notepad)",
        TargetTooltip = "Leave blank for full screen, or enter process name like notepad for Private mode",
        SecVoice = "Interface & Voice",
        ToggleBorderTitle = "Hide Capture Border",
        ToggleBorderSub = "Disable Win11 yellow screen-capture border",
        ToggleIslandTitle = "Dynamic Island",
        ToggleIslandSub = "Liquid Glass · High-FPS VSync · Capture-excluded",
        ToggleWhisperTitle = "Local Speech Recognition",
        ToggleWhisperSub = "12-thread silent background Whisper server",
        ToggleSpeakTitle = "Neural Voice Reply",
        ToggleSpeakSub = "Pipelined speech · Press Esc to mute instantly",
        VoiceLabel = "Voice",
        VoiceNames = ["Xiaoxiao · Natural Female", "Yunxi · Warm Male", "Xiaoyi · Bright Female", "Yunjian · Deep Male", "System Offline (WinRT)"],
        SecModel = "Model & Credentials",
        KeyChecking = "Checking key...",
        KeySaved = "● API Key Saved",
        KeyMissing = "○ API Key Not Set",
        KeyNoClient = "Client not found",
        KeyUnknown = "Unknown",
        ProviderPlaceholder = "Provider / Model",
        BaseUrlPlaceholder = "Base URL (ending with /v1)",
        ApiKeyTooltip = "Stored securely in Windows Credential Manager only",
        FeedTitle = "Live Voice & Replies",
        HintTalk = "Hold to talk",
        HintMute = "Mute",
        HintStop = "Emergency stop",
        FooterText = "AeroVision for Windows · MIT License",
        RoleUser = "You",
        RoleAssistant = "AeroVision",
        RoleError = "Notice",
        RoleSystem = "System",
        MsgReady = "Ready: Click \"Start AeroVision\" at top right, then hold Ctrl+Space to talk.",
        MsgStarted = "Started (mode: {0})",
        MsgExited = "Session ended (background brain cleaned up automatically).",
        MsgConfigSaved = "Configuration saved (no secrets written to disk).",
        MsgKeyEmpty = "Please enter an API key first.",
        MsgKeySavedOk = "API key securely stored in Windows Credential Manager.",
        MsgKeySaveFail = "Failed to save key. Please check Credential Manager permissions.",
    };

    private static readonly UiStrings Ko = new()
    {
        AppSubtitle = "리퀴드 글래스 · 음성 및 화면 어시스턴트",
        StatusStopped = "중지됨",
        StatusRunning = "실행 중 · Ctrl+Space 누르기",
        StatusListening = "듣는 중...",
        StatusTranscribing = "음성 변환 중...",
        StatusThinking = "생각하는 중...",
        StatusSpeaking = "말하는 중",
        StatusReady = "준비됨 · Ctrl+Space 누르기",
        StatusNotice = "알림",
        BtnStart = "AeroVision 시작",
        BtnStop = "중지",
        BtnClear = "지우기",
        BtnSaveKey = "키 저장",
        BtnSaveConfig = "모델 및 주소 저장",
        SecMode = "실행 모드",
        ModeDryRun = "연습 모드",
        ModeDryRunTip = "화면을 보고 응답만 하며 실제 클릭/입력은 하지 않음",
        ModeBackground = "백그라운드",
        ModeBackgroundTip = "커서를 뺏지 않고 대상 앱만 백그라운드에서 제어",
        ModeDrive = "직접 제어",
        ModeDriveTip = "마우스와 키보드를 직접 제어하여 작업 수행 (확인 필요)",
        TargetPlaceholder = "대상 앱 (비우면 전체 화면, 예: notepad)",
        TargetTooltip = "비우면 전체 화면, 프로세스 이름(예: notepad) 입력 시 해당 앱만 캡처",
        SecVoice = "인터페이스 및 음성",
        ToggleBorderTitle = "캡처 노란 테두리 숨기기",
        ToggleBorderSub = "Win11 화면 녹화 노란 테두리 끄기",
        ToggleIslandTitle = "상단 다이나믹 아일랜드",
        ToggleIslandSub = "리퀴드 글래스 · 고주사율 · 캡처 제외",
        ToggleWhisperTitle = "로컬 음성 인식",
        ToggleWhisperSub = "12스레드 무창 백그라운드 고속 인식",
        ToggleSpeakTitle = "신경망 자연 음성 읽기",
        ToggleSpeakSub = "문장별 즉시 재생 · Esc로 즉시 음소거",
        VoiceLabel = "음성 선택",
        VoiceNames = ["샤오샤오 · 자연 여성", "윈시 · 밝은 남성", "샤오이 · 경쾌한 여성", "윈젠 · 차분한 남성", "시스템 오프라인 음성"],
        SecModel = "모델 및 자격 증명",
        KeyChecking = "키 확인 중...",
        KeySaved = "● 자격 증명 관리자 저장됨",
        KeyMissing = "○ API 키 미설정",
        KeyNoClient = "클라이언트 없음",
        KeyUnknown = "알 수 없음",
        ProviderPlaceholder = "제공자 / 모델 이름",
        BaseUrlPlaceholder = "API 기본 주소 (/v1 까지)",
        ApiKeyTooltip = "Windows 자격 증명 관리자에만 안전하게 저장됩니다",
        FeedTitle = "실시간 음성 및 응답",
        HintTalk = "길게 눌러 말하기",
        HintMute = "음소거",
        HintStop = "긴급 정지",
        FooterText = "AeroVision for Windows · 오픈소스",
        RoleUser = "나",
        RoleAssistant = "AeroVision",
        RoleError = "알림",
        RoleSystem = "시스템",
        MsgReady = "준비 완료: 오른쪽 위「AeroVision 시작」을 누른 뒤 Ctrl+Space를 길게 눌러 말하세요.",
        MsgStarted = "시작됨 (모드: {0})",
        MsgExited = "세션이 종료되었습니다 (백그라운드 프로세스 자동 정리됨).",
        MsgConfigSaved = "설정이 저장되었습니다 (키 제외).",
        MsgKeyEmpty = "먼저 API 키를 입력해 주세요.",
        MsgKeySavedOk = "API 키가 Windows 자격 증명 관리자에 안전하게 저장되었습니다.",
        MsgKeySaveFail = "키 저장에 실패했습니다.",
    };

    private static readonly UiStrings Ja = new()
    {
        AppSubtitle = "リキッドグラス · 音声＆画面アシスタント",
        StatusStopped = "停止中",
        StatusRunning = "稼働中 · Ctrl+Space 長押し",
        StatusListening = "聞いています...",
        StatusTranscribing = "文字起こし中...",
        StatusThinking = "考えています...",
        StatusSpeaking = "読み上げ中",
        StatusReady = "待機中 · Ctrl+Space 長押し",
        StatusNotice = "お知らせ",
        BtnStart = "AeroVision 起動",
        BtnStop = "停止",
        BtnClear = "クリア",
        BtnSaveKey = "キー保存",
        BtnSaveConfig = "モデルとURLを保存",
        SecMode = "動作モード",
        ModeDryRun = "テスト",
        ModeDryRunTip = "画面を見て返答するのみ（クリックや入力は行いません）",
        ModeBackground = "裏操作",
        ModeBackgroundTip = "カーソルを奪わず対象アプリをバックグラウンド操作",
        ModeDrive = "自動操作",
        ModeDriveTip = "マウスとキーボードを直接操作して実行（確認あり）",
        TargetPlaceholder = "対象アプリ（空欄＝全画面、例: notepad）",
        TargetTooltip = "空欄で全画面、プロセス名（例: notepad）入力でそのアプリのみ対象",
        SecVoice = "表示と音声",
        ToggleBorderTitle = "録画の黄色枠を隠す",
        ToggleBorderSub = "Win11 画面キャプチャ時の黄色い枠を非表示",
        ToggleIslandTitle = "上部ダイナミックアイランド",
        ToggleIslandSub = "リキッドグラス · 高リフレッシュ · 撮影除外",
        ToggleWhisperTitle = "ローカル音声認識",
        ToggleWhisperSub = "12スレッド高速バックグラウンド認識",
        ToggleSpeakTitle = "ニューラル自然音声",
        ToggleSpeakSub = "文単位で即時再生 · Esc で即ミュート",
        VoiceLabel = "読み上げ音声",
        VoiceNames = ["暁暁 · 自然な女性声", "雲希 · 明るい男性声", "暁伊 · 爽やかな女性声", "雲健 · 落ち着いた男性声", "システムオフライン音声"],
        SecModel = "モデルと認証情報",
        KeyChecking = "キー確認中...",
        KeySaved = "● 資格情報マネージャー保存済",
        KeyMissing = "○ APIキー未設定",
        KeyNoClient = "クライアント未検出",
        KeyUnknown = "不明",
        ProviderPlaceholder = "プロバイダー / モデル名",
        BaseUrlPlaceholder = "ベースURL（/v1 まで）",
        ApiKeyTooltip = "Windows 資格情報マネージャーに安全に保存されます",
        FeedTitle = "リアルタイム音声と応答",
        HintTalk = "長押しで話す",
        HintMute = "ミュート",
        HintStop = "緊急停止",
        FooterText = "AeroVision for Windows · MITライセンス",
        RoleUser = "あなた",
        RoleAssistant = "AeroVision",
        RoleError = "お知らせ",
        RoleSystem = "システム",
        MsgReady = "準備完了：右上の「AeroVision 起動」を押し、Ctrl+Space を長押しして話しかけてください。",
        MsgStarted = "起動しました（モード：{0}）",
        MsgExited = "セッションが終了しました（バックグラウンド処理は自動解放済み）。",
        MsgConfigSaved = "設定を保存しました（キーは除く）。",
        MsgKeyEmpty = "先に API キーを入力してください。",
        MsgKeySavedOk = "API キーを Windows 資格情報マネージャーに保存しました。",
        MsgKeySaveFail = "キーの保存に失敗しました。",
    };
}

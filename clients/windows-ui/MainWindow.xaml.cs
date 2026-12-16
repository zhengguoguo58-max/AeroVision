using System.Diagnostics;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.RegularExpressions;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Input;
using System.Windows.Interop;
using System.Windows.Media;
using System.Windows.Media.Animation;
using System.Windows.Threading;

namespace FreefallUI;

public partial class MainWindow : Window
{
    private const int DWMWA_USE_IMMUTABLE_DARK_MODE = 20;
    private const int DWMWA_WINDOW_CORNER_PREFERENCE = 33;
    private const int DWMWA_SYSTEMBACKDROP_TYPE = 38;
    private const int DWMWCP_ROUND = 2;
    private const int DWMSBT_TRANSIENTWINDOW = 3; // Win11 real-time Acrylic Liquid Glass backdrop

    [StructLayout(LayoutKind.Sequential)]
    private struct MARGINS { public int Left, Right, Top, Bottom; }

    [DllImport("dwmapi.dll")]
    private static extern int DwmSetWindowAttribute(IntPtr hwnd, int attr, ref int attrValue, int attrSize);

    [DllImport("dwmapi.dll")]
    private static extern int DwmExtendFrameIntoClientArea(IntPtr hwnd, ref MARGINS margins);

    private const uint WDA_EXCLUDEFROMCAPTURE = 0x00000011;
    private const int WM_SETICON = 0x0080;
    private const int ICON_SMALL = 0;
    private const int ICON_BIG = 1;

    [DllImport("user32.dll")]
    private static extern bool SetWindowDisplayAffinity(IntPtr hwnd, uint dwAffinity);

    [DllImport("user32.dll", CharSet = CharSet.Auto)]
    private static extern IntPtr SendMessage(IntPtr hWnd, int msg, IntPtr wParam, IntPtr lParam);

    [DllImport("shell32.dll", CharSet = CharSet.Unicode)]
    private static extern uint ExtractIconEx(string lpszFile, int nIconIndex, out IntPtr phiconLarge, out IntPtr phiconSmall, uint nIcons);

    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool DestroyIcon(IntPtr hIcon);

    private IntPtr _hIconBig = IntPtr.Zero;
    private IntPtr _hIconSmall = IntPtr.Zero;

    private Process? _clientProc;
    private Process? _whisperProc;
    private readonly DispatcherTimer _uptimeTimer = new() { Interval = TimeSpan.FromSeconds(1) };
    private DateTime _startedAt;
    private string _repoRoot = "";
    private string _langCode = "zh-CN";
    private UiStrings _t = Localization.Get("zh-CN");
    private string _currentStatusKey = "stopped";
    private string _micDeviceName = "";
    private string _keyStateKind = "checking";

    public MainWindow()
    {
        InitializeComponent();
        SourceInitialized += OnSourceInitialized;
        Closing += OnClosing;
        _uptimeTimer.Tick += (_, _) =>
        {
            if (_clientProc is { HasExited: false })
            {
                var elapsed = DateTime.Now - _startedAt;
                ClockText.Text = $"{(int)elapsed.TotalMinutes:00}:{elapsed.Seconds:00}";
            }
        };

        _repoRoot = LocateRepoRoot();
        LoadSavedLanguage();
        LoadConfig();
        RefreshKeyStatus();
        AppendBubble("system", _t.MsgReady);
    }

    private static string LangPath() =>
        Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.UserProfile), ".config", "freefall", "ui_lang.txt");

    private static string DetectSystemLanguage()
    {
        var name = System.Globalization.CultureInfo.CurrentUICulture.Name.ToLowerInvariant();
        if (name.StartsWith("zh-tw") || name.StartsWith("zh-hk") || name.StartsWith("zh-mo") || name.Contains("hant"))
            return "zh-TW";
        if (name.StartsWith("zh"))
            return "zh-CN";
        if (name.StartsWith("ja"))
            return "ja";
        if (name.StartsWith("ko"))
            return "ko";
        return "en";
    }

    private void LoadSavedLanguage()
    {
        string code = DetectSystemLanguage();
        try
        {
            if (File.Exists(LangPath()))
            {
                var saved = File.ReadAllText(LangPath(), Encoding.UTF8).Trim();
                if (Localization.Languages.Any(l => l.Code == saved))
                    code = saved;
            }
        }
        catch { }
        _langCode = code;
        for (int i = 0; i < LangCombo.Items.Count; i++)
        {
            if ((LangCombo.Items[i] as ComboBoxItem)?.Tag as string == code)
            {
                LangCombo.SelectedIndex = i;
                break;
            }
        }
        ApplyLanguage(code, save: false);
    }

    private void LangCombo_SelectionChanged(object sender, SelectionChangedEventArgs e)
    {
        if (!IsLoaded) return;
        if ((LangCombo.SelectedItem as ComboBoxItem)?.Tag is string code && code != _langCode)
        {
            ApplyLanguage(code, save: true);
        }
    }

    private void ApplyLanguage(string code, bool save)
    {
        _langCode = code;
        _t = Localization.Get(code);
        if (save)
        {
            try
            {
                var p = LangPath();
                Directory.CreateDirectory(Path.GetDirectoryName(p)!);
                File.WriteAllText(p, code, new UTF8Encoding(false));
            }
            catch { }
        }

        AppSubtitleText.Text = _t.AppSubtitle;
        SecModeText.Text = _t.SecMode;
        ModeDryRun.Content = _t.ModeDryRun;
        ModeDryRun.ToolTip = _t.ModeDryRunTip;
        ModeBackground.Content = _t.ModeBackground;
        ModeBackground.ToolTip = _t.ModeBackgroundTip;
        ModeDrive.Content = _t.ModeDrive;
        ModeDrive.ToolTip = _t.ModeDriveTip;
        TargetAppBox.Tag = _t.TargetPlaceholder;
        TargetAppBox.ToolTip = _t.TargetTooltip;

        SecVoiceText.Text = _t.SecVoice;
        ToggleBorderTitle.Text = _t.ToggleBorderTitle;
        ToggleBorderSub.Text = _t.ToggleBorderSub;
        ToggleIslandTitle.Text = _t.ToggleIslandTitle;
        ToggleIslandSub.Text = _t.ToggleIslandSub;
        ToggleWhisperTitle.Text = _t.ToggleWhisperTitle;
        ToggleWhisperSub.Text = _t.ToggleWhisperSub;
        ToggleSpeakTitle.Text = _t.ToggleSpeakTitle;
        ToggleSpeakSub.Text = _t.ToggleSpeakSub;
        VoiceLabelText.Text = _t.VoiceLabel;
        VoiceItem0.Content = _t.VoiceNames[0];
        VoiceItem1.Content = _t.VoiceNames[1];
        VoiceItem2.Content = _t.VoiceNames[2];
        VoiceItem3.Content = _t.VoiceNames[3];
        VoiceItem4.Content = _t.VoiceNames[4];

        SecModelText.Text = _t.SecModel;
        ProviderBox.Tag = _t.ProviderPlaceholder;
        BaseUrlBox.Tag = _t.BaseUrlPlaceholder;
        ApiKeyBox.ToolTip = _t.ApiKeyTooltip;
        SaveKeyBtn.Content = _t.BtnSaveKey;
        SaveConfigBtn.Content = _t.BtnSaveConfig;

        FeedTitleText.Text = _t.FeedTitle;
        HintTalkText.Text = _t.HintTalk;
        HintMuteText.Text = _t.HintMute;
        DeviceInfoText.Text = string.IsNullOrEmpty(_micDeviceName) ? _t.HintStop : $"{_t.HintStop} · {_micDeviceName}";
        ClearFeedBtn.Content = _t.BtnClear;
        FooterTextBlock.Text = _t.FooterText;

        bool running = _clientProc is { HasExited: false };
        ToggleRunBtn.Content = running ? _t.BtnStop : _t.BtnStart;
        StatusText.Text = _currentStatusKey switch
        {
            "running" => _t.StatusRunning,
            "listening" => _t.StatusListening,
            "transcribing" => _t.StatusTranscribing,
            "thinking" => _t.StatusThinking,
            "speaking" => _t.StatusSpeaking,
            "ready" => _t.StatusReady,
            "notice" => _t.StatusNotice,
            _ => _t.StatusStopped,
        };
        KeyStatusText.Text = _keyStateKind switch
        {
            "saved" => _t.KeySaved,
            "missing" => _t.KeyMissing,
            "noclient" => _t.KeyNoClient,
            "unknown" => _t.KeyUnknown,
            _ => _t.KeyChecking,
        };
    }

    private void OnSourceInitialized(object? sender, EventArgs e)
    {
        var hwnd = new WindowInteropHelper(this).Handle;
        ApplyNativeTaskbarIcon(hwnd);
        int dark = 1;
        DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMUTABLE_DARK_MODE, ref dark, sizeof(int));
        int corner = DWMWCP_ROUND;
        DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, ref corner, sizeof(int));
        // Exclude FreefallUI itself from WGC screen capture so the AI always sees the unobstructed desktop.
        SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);

        // Enable native Win11 Acrylic Liquid Glass backdrop; fall back cleanly on HighContrast or Win10.
        if (!SystemParameters.HighContrast)
        {
            var src = HwndSource.FromHwnd(hwnd);
            if (src?.CompositionTarget != null)
            {
                src.CompositionTarget.BackgroundColor = Colors.Transparent;
            }
            var margins = new MARGINS { Left = -1, Right = -1, Top = -1, Bottom = -1 };
            DwmExtendFrameIntoClientArea(hwnd, ref margins);
            int backdrop = DWMSBT_TRANSIENTWINDOW;
            int hr = DwmSetWindowAttribute(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, ref backdrop, sizeof(int));
            if (hr != 0)
            {
                RootBackdrop.Background = (Brush)FindResource("CanvasBrush");
            }
        }
        else
        {
            RootBackdrop.Background = (Brush)FindResource("CanvasBrush");
        }
    }

    private void ApplyNativeTaskbarIcon(IntPtr hwnd)
    {
        try
        {
            var exePath = Environment.ProcessPath;
            if (string.IsNullOrEmpty(exePath) || !File.Exists(exePath)) return;
            if (ExtractIconEx(exePath, 0, out var big, out var small, 1) > 0)
            {
                if (big != IntPtr.Zero)
                {
                    _hIconBig = big;
                    SendMessage(hwnd, WM_SETICON, (IntPtr)ICON_BIG, big);
                }
                if (small != IntPtr.Zero)
                {
                    _hIconSmall = small;
                    SendMessage(hwnd, WM_SETICON, (IntPtr)ICON_SMALL, small);
                }
            }
        }
        catch { /* fallback to XAML Window.Icon */ }
    }

    private static string LocateRepoRoot()
    {
        var dir = new DirectoryInfo(AppContext.BaseDirectory);
        while (dir != null)
        {
            if (File.Exists(Path.Combine(dir.FullName, "pyproject.toml")))
                return dir.FullName;
            dir = dir.Parent;
        }
        return Directory.Exists(Environment.CurrentDirectory)
            ? Environment.CurrentDirectory
            : AppContext.BaseDirectory;
    }

    private string ClientExePath()
    {
        var rel = Path.Combine(_repoRoot, "clients", "target", "release", "freefall-windows.exe");
        if (File.Exists(rel)) return rel;
        var sibling = Path.Combine(AppContext.BaseDirectory, "freefall-windows.exe");
        if (File.Exists(sibling)) return sibling;
        return rel;
    }

    private static string ConfigPath() =>
        Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.UserProfile), ".config", "freefall", "config.toml");

    private void LoadConfig()
    {
        ProviderBox.Text = "gemini:gemini-3.5-flash-lite";
        BaseUrlBox.Text = "";
        var path = ConfigPath();
        if (!File.Exists(path)) return;
        try
        {
            var content = File.ReadAllText(path, Encoding.UTF8);
            var pm = Regex.Match(content, @"^\s*provider\s*=\s*""([^""]+)""", RegexOptions.Multiline);
            if (pm.Success) ProviderBox.Text = pm.Groups[1].Value;
            var um = Regex.Match(content, @"^\s*openai-compatible\s*=\s*""([^""]+)""", RegexOptions.Multiline);
            if (um.Success) BaseUrlBox.Text = um.Groups[1].Value;
        }
        catch { /* keep defaults */ }
    }

    private void SaveConfigBtn_Click(object sender, RoutedEventArgs e)
    {
        try
        {
            var path = ConfigPath();
            Directory.CreateDirectory(Path.GetDirectoryName(path)!);
            var provider = ProviderBox.Text.Trim();
            var baseUrl = BaseUrlBox.Text.Trim().TrimEnd('/');
            var sttLine = LiveToggle.IsChecked == true ? "" : "stt = \"whisper-local\"\n";
            var toml =
                $"provider = \"{provider}\"\n" +
                "live_provider = \"gemini-live:gemini-4-live\"\n" +
                "decider = \"local\"\n" +
                sttLine +
                "stt_language = \"zh\"\n" +
                "max_edge = 960\n" +
                "jpeg_quality = 58\n" +
                "max_tokens = 280\n\n" +
                "[base_urls]\n" +
                $"openai-compatible = \"{baseUrl}\"\n";
            File.WriteAllText(path, toml, new UTF8Encoding(false));
            AppendBubble("system", _t.MsgConfigSaved);
        }
        catch (Exception ex)
        {
            AppendBubble("error", $"保存配置失败：{ex.Message}");
        }
    }

    private void SaveKeyBtn_Click(object sender, RoutedEventArgs e)
    {
        var key = ApiKeyBox.Password.Trim();
        if (string.IsNullOrEmpty(key))
        {
            AppendBubble("error", _t.MsgKeyEmpty);
            return;
        }
        var exe = ClientExePath();
        if (!File.Exists(exe))
        {
            AppendBubble("error", $"未找到客户端：{exe}");
            return;
        }
        try
        {
            string keyName = (key.StartsWith("AIza") || key.StartsWith("AQ.") || ProviderBox.Text.Trim().StartsWith("gemini", StringComparison.OrdinalIgnoreCase))
                ? "GEMINI_API_KEY"
                : "OPENAI_COMPATIBLE_API_KEY";
            var psi = new ProcessStartInfo(exe, $"--set-key {keyName}")
            {
                UseShellExecute = false,
                RedirectStandardInput = true,
                RedirectStandardOutput = true,
                RedirectStandardError = true,
                CreateNoWindow = true,
            };
            using var p = Process.Start(psi)!;
            p.StandardInput.WriteLine(key);
            p.StandardInput.Close();
            p.WaitForExit(5000);
            ApiKeyBox.Clear();
            RefreshKeyStatus();
            AppendBubble("system", p.ExitCode == 0 ? _t.MsgKeySavedOk : _t.MsgKeySaveFail);
        }
        catch (Exception ex)
        {
            AppendBubble("error", $"存 Key 异常：{ex.Message}");
        }
    }

    private void RefreshKeyStatus()
    {
        var exe = ClientExePath();
        if (!File.Exists(exe))
        {
            _keyStateKind = "noclient";
            KeyStatusText.Text = _t.KeyNoClient;
            return;
        }
        try
        {
            var psi = new ProcessStartInfo(exe, "--list-keys")
            {
                UseShellExecute = false,
                RedirectStandardOutput = true,
                CreateNoWindow = true,
            };
            using var p = Process.Start(psi)!;
            var outText = p.StandardOutput.ReadToEnd();
            p.WaitForExit(3000);
            bool saved = outText.Split('\n').Any(l =>
                (l.StartsWith("GEMINI_API_KEY") || l.StartsWith("OPENAI_COMPATIBLE_API_KEY")) && l.Contains("saved"));
            _keyStateKind = saved ? "saved" : "missing";
            KeyStatusText.Text = saved ? _t.KeySaved : _t.KeyMissing;
            KeyStatusText.Foreground = (Brush)FindResource(saved ? "GreenBrush" : "AmberBrush");
        }
        catch
        {
            _keyStateKind = "unknown";
            KeyStatusText.Text = _t.KeyUnknown;
        }
    }

    private bool _pttSwallowSpace;
    private double _segPos;
    private double _segVel;
    private double _segTarget;
    private DateTime _segLastTick;
    private bool _segAnimating;

    private void SegmentTrack_SizeChanged(object sender, SizeChangedEventArgs e)
    {
        double inner = Math.Max(0, SegmentTrack.ActualWidth - 6);
        double pillW = inner / 3.0;
        SegmentPill.Width = pillW;
        int idx = ModeBackground.IsChecked == true ? 1 : ModeDrive.IsChecked == true ? 2 : 0;
        _segTarget = idx * pillW;
        if (!_segAnimating)
        {
            _segPos = _segTarget;
            SegmentPillX.X = _segPos;
        }
    }

    private void ModeRadio_Checked(object sender, RoutedEventArgs e)
    {
        if (SegmentTrack == null || SegmentPill == null) return;
        double inner = Math.Max(0, SegmentTrack.ActualWidth - 6);
        if (inner <= 0) return;
        double pillW = inner / 3.0;
        SegmentPill.Width = pillW;
        int idx = ModeBackground.IsChecked == true ? 1 : ModeDrive.IsChecked == true ? 2 : 0;
        _segTarget = idx * pillW;
        if (!_segAnimating)
        {
            _segAnimating = true;
            _segLastTick = DateTime.UtcNow;
            CompositionTarget.Rendering += OnSegmentSpringTick;
        }
    }

    private void OnSegmentSpringTick(object? sender, EventArgs e)
    {
        var now = DateTime.UtcNow;
        double dt = Math.Clamp((now - _segLastTick).TotalSeconds, 0.001, 0.033);
        _segLastTick = now;

        // Real iOS underdamped spring physics (120Hz/144Hz native WPF CompositionTarget)
        const double stiffness = 240.0;
        const double damping = 18.5;
        double h = dt * 0.5;
        for (int i = 0; i < 2; i++)
        {
            double acc = (_segTarget - _segPos) * stiffness - _segVel * damping;
            _segVel += acc * h;
            _segPos += _segVel * h;
        }
        SegmentPillX.X = _segPos;

        if (Math.Abs(_segTarget - _segPos) < 0.15 && Math.Abs(_segVel) < 0.5)
        {
            _segPos = _segTarget;
            _segVel = 0;
            SegmentPillX.X = _segPos;
            _segAnimating = false;
            CompositionTarget.Rendering -= OnSegmentSpringTick;
        }
    }

    protected override void OnPreviewKeyDown(KeyEventArgs e)
    {
        if (e.Key == Key.Space && (Keyboard.Modifiers & ModifierKeys.Control) != 0)
        {
            _pttSwallowSpace = true;
            e.Handled = true;
            return;
        }
        base.OnPreviewKeyDown(e);
    }

    protected override void OnPreviewKeyUp(KeyEventArgs e)
    {
        if (e.Key == Key.Space && (_pttSwallowSpace || (Keyboard.Modifiers & ModifierKeys.Control) != 0))
        {
            _pttSwallowSpace = false;
            e.Handled = true;
            return;
        }
        base.OnPreviewKeyUp(e);
    }

    private void ToggleRunBtn_Click(object sender, RoutedEventArgs e)
    {
        Keyboard.ClearFocus();
        if (_clientProc is { HasExited: false })
        {
            StopAll();
        }
        else
        {
            StartAll();
        }
    }

    private void StartAll()
    {
        var exe = ClientExePath();
        if (!File.Exists(exe))
        {
            AppendBubble("error", $"找不到 freefall-windows.exe：{exe}");
            return;
        }

        bool liveMode = LiveToggle.IsChecked == true;
        if (!liveMode && WhisperToggle.IsChecked == true)
        {
            EnsureWhisper();
        }

        var mode = ModeBackground.IsChecked == true ? "background"
                 : ModeDrive.IsChecked == true ? "drive"
                 : "dry-run";
        var args = new List<string> { "--desktop", "--mode", mode, "--seconds", "86400" };
        if (liveMode) args.Add("--live");
        if (HideBorderToggle.IsChecked == true) args.Add("--no-border");
        if (OverlayToggle.IsChecked != true) args.Add("--no-overlay");
        if (SpeakToggle.IsChecked != true) args.Add("--no-speak");
        var target = TargetAppBox.Text.Trim();
        if (!string.IsNullOrEmpty(target))
        {
            args.Add("--private");
            args.Add(target);
        }

        var psi = new ProcessStartInfo(exe)
        {
            WorkingDirectory = _repoRoot,
            UseShellExecute = false,
            RedirectStandardOutput = true,
            RedirectStandardError = true,
            StandardOutputEncoding = Encoding.UTF8,
            StandardErrorEncoding = Encoding.UTF8,
            CreateNoWindow = true,
        };
        var selectedVoice = (VoiceCombo.SelectedItem as ComboBoxItem)?.Tag as string ?? "zh-CN-XiaoxiaoNeural";
        psi.Environment["FREEFALL_TTS_VOICE"] = selectedVoice;
        foreach (var a in args) psi.ArgumentList.Add(a);

        try
        {
            _clientProc = new Process { StartInfo = psi, EnableRaisingEvents = true };
            _clientProc.OutputDataReceived += (_, ev) => { if (ev.Data != null) HandleLine(ev.Data); };
            _clientProc.ErrorDataReceived += (_, ev) => { if (ev.Data != null) HandleLine(ev.Data); };
            _clientProc.Exited += (_, _) => Dispatcher.Invoke(OnClientExited);
            _clientProc.Start();
            _clientProc.BeginOutputReadLine();
            _clientProc.BeginErrorReadLine();

            _startedAt = DateTime.Now;
            _uptimeTimer.Start();
            _currentStatusKey = "running";
            SetStatus(_t.StatusRunning, "GreenBrush");
            ToggleRunBtn.Content = _t.BtnStop;
            ToggleRunBtn.Background = (Brush)FindResource("RedBrush");
            var modeLabel = mode == "background" ? _t.ModeBackground : mode == "drive" ? _t.ModeDrive : _t.ModeDryRun;
            AppendBubble("system", string.Format(_t.MsgStarted, modeLabel));

            // Skydive-style clutter-free desktop: auto-minimize the settings panel once the floating island takes over.
            if (OverlayToggle.IsChecked == true && liveMode)
            {
                var minTimer = new DispatcherTimer { Interval = TimeSpan.FromMilliseconds(750) };
                minTimer.Tick += (_, _) =>
                {
                    minTimer.Stop();
                    if (_clientProc is { HasExited: false } && WindowState == WindowState.Normal)
                    {
                        WindowState = WindowState.Minimized;
                    }
                };
                minTimer.Start();
            }
        }
        catch (Exception ex)
        {
            AppendBubble("error", $"启动失败：{ex.Message}");
            StopAll();
        }
    }

    private (string? exe, string? model) FindWhisper()
    {
        var envExe = Environment.GetEnvironmentVariable("WHISPER_SERVER_EXE");
        var envModel = Environment.GetEnvironmentVariable("WHISPER_MODEL_PATH");
        if (!string.IsNullOrWhiteSpace(envExe) && File.Exists(envExe) &&
            !string.IsNullOrWhiteSpace(envModel) && File.Exists(envModel))
        {
            return (envExe, envModel);
        }

        var roots = new[]
        {
            Path.Combine(_repoRoot, "whisper-local"),
            Path.Combine(AppContext.BaseDirectory, "whisper-local"),
            Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "AeroVision", "whisper-local"),
            Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "whisper-local"),
            @"D:\whisper-local",
        };
        foreach (var root in roots)
        {
            var exeCandidates = new[]
            {
                Path.Combine(root, "whisper-server.exe"),
                Path.Combine(root, "bin", "Release", "whisper-server.exe"),
                Path.Combine(root, "bin", "whisper-server.exe"),
            };
            var modelCandidates = new[]
            {
                Path.Combine(root, "models", "ggml-base.bin"),
                Path.Combine(root, "ggml-base.bin"),
            };
            var exe = exeCandidates.FirstOrDefault(File.Exists);
            var model = modelCandidates.FirstOrDefault(File.Exists);
            if (exe != null && model != null)
                return (exe, model);
        }
        return (null, null);
    }

    private void EnsureWhisper()
    {
        if (_whisperProc is { HasExited: false }) return;
        var (whisperExe, modelPath) = FindWhisper();
        if (whisperExe == null || modelPath == null)
        {
            AppendBubble("system", "未检测到本地 Whisper 服务（可设置 WHISPER_SERVER_EXE 与 WHISPER_MODEL_PATH），已跳过。");
            return;
        }
        try
        {
            var psi = new ProcessStartInfo(whisperExe)
            {
                UseShellExecute = false,
                CreateNoWindow = true,
            };
            int threads = Math.Clamp(Environment.ProcessorCount - 4, 4, 12);
            psi.ArgumentList.Add("--host"); psi.ArgumentList.Add("127.0.0.1");
            psi.ArgumentList.Add("--port"); psi.ArgumentList.Add("8178");
            psi.ArgumentList.Add("--inference-path"); psi.ArgumentList.Add("/v1/audio/transcriptions");
            psi.ArgumentList.Add("-t"); psi.ArgumentList.Add(threads.ToString());
            psi.ArgumentList.Add("-l"); psi.ArgumentList.Add("zh");
            psi.ArgumentList.Add("-nt");
            psi.ArgumentList.Add("-fa");
            psi.ArgumentList.Add("-bs"); psi.ArgumentList.Add("1");
            psi.ArgumentList.Add("-m"); psi.ArgumentList.Add(modelPath);
            _whisperProc = Process.Start(psi);
        }
        catch (Exception ex)
        {
            AppendBubble("error", $"本地 Whisper 启动失败：{ex.Message}");
        }
    }

    private void HandleLine(string line)
    {
        Dispatcher.Invoke(() =>
        {
            if (line.StartsWith("Microphone: "))
            {
                _micDeviceName = line["Microphone: ".Length..];
                DeviceInfoText.Text = $"{_t.HintStop} · {_micDeviceName}";
            }
            else if (line.StartsWith("[listening"))
            {
                _currentStatusKey = "listening";
                SetStatus(_t.StatusListening, "GreenBrush");
            }
            else if (line.StartsWith("[transcribing"))
            {
                _currentStatusKey = "transcribing";
                SetStatus(_t.StatusTranscribing, "AmberBrush");
            }
            else if (line.StartsWith("[transcript] "))
            {
                var txt = line["[transcript] ".Length..];
                _currentStatusKey = "thinking";
                SetStatus(_t.StatusThinking, "AmberBrush");
                AppendBubble("user", txt);
            }
            else if (line.StartsWith("[say] "))
            {
                var txt = line["[say] ".Length..];
                _currentStatusKey = "speaking";
                SetStatus(_t.StatusSpeaking, "PurpleBrush");
                AppendBubble("assistant", txt);
            }
            else if (line.StartsWith("[done] "))
            {
                var txt = line["[done] ".Length..];
                _currentStatusKey = "ready";
                SetStatus(_t.StatusReady, "AccentBrush");
                AppendBubble("assistant", txt);
            }
            else if (line.StartsWith("[action] "))
            {
                var act = line["[action] ".Length..];
                AppendBubble("action", $"⚡ {act}");
            }
            else if (line.StartsWith("[live-state] "))
            {
                var st = line["[live-state] ".Length..].Trim();
                if (st is "listening" or "ready" or "connected")
                {
                    _currentStatusKey = "listening";
                    SetStatus(_t.StatusListening, "GreenBrush");
                }
                else if (st == "speaking")
                {
                    _currentStatusKey = "speaking";
                    SetStatus(_t.StatusSpeaking, "PurpleBrush");
                }
                else if (st is "thinking" or "working" or "connecting")
                {
                    _currentStatusKey = "thinking";
                    SetStatus(_t.StatusThinking, "AmberBrush");
                }
            }
            else if (line.StartsWith("[error] ") || line.StartsWith("error: ") || line.Contains("panicked at"))
            {
                _currentStatusKey = "notice";
                SetStatus(_t.StatusNotice, "RedBrush");
                AppendBubble("error", line);
            }
        });
    }

    private void OnClientExited()
    {
        _uptimeTimer.Stop();
        _currentStatusKey = "stopped";
        SetStatus(_t.StatusStopped, "LabelSecondaryBrush");
        ToggleRunBtn.Content = _t.BtnStart;
        ToggleRunBtn.Background = (Brush)FindResource("AccentFillBrush");
        AppendBubble("system", _t.MsgExited);
    }

    private void StopAll()
    {
        _uptimeTimer.Stop();
        try
        {
            if (_clientProc is { HasExited: false })
            {
                _clientProc.Kill(entireProcessTree: true);
                _clientProc.WaitForExit(2000);
            }
        }
        catch { }
        _clientProc = null;

        try
        {
            if (_whisperProc is { HasExited: false })
            {
                _whisperProc.Kill(entireProcessTree: true);
                _whisperProc.WaitForExit(2000);
            }
        }
        catch { }
        _whisperProc = null;

        _currentStatusKey = "stopped";
        SetStatus(_t.StatusStopped, "LabelSecondaryBrush");
        ToggleRunBtn.Content = _t.BtnStart;
        ToggleRunBtn.Background = (Brush)FindResource("AccentFillBrush");
    }

    private void SetStatus(string text, string brushKey)
    {
        var brush = (Brush)FindResource(brushKey);
        StatusText.Text = text;
        StatusDot.Fill = brush;
        StatusHalo.Fill = brush;

        // iOS spring pop on status capsule change
        var popEase = new BackEase { EasingMode = EasingMode.EaseOut, Amplitude = 0.45 };
        var popX = new DoubleAnimation(1.045, 1.0, TimeSpan.FromMilliseconds(320)) { EasingFunction = popEase };
        var popY = new DoubleAnimation(1.045, 1.0, TimeSpan.FromMilliseconds(320)) { EasingFunction = popEase };
        CapsuleScale.BeginAnimation(ScaleTransform.ScaleXProperty, popX);
        CapsuleScale.BeginAnimation(ScaleTransform.ScaleYProperty, popY);

        // Smooth breathing halo when active; stop cleanly when idle/stopped
        bool active = brushKey != "LabelSecondaryBrush";
        if (active)
        {
            var pulseEase = new SineEase { EasingMode = EasingMode.EaseOut };
            var haloScaleAnim = new DoubleAnimation(1.0, 2.0, TimeSpan.FromMilliseconds(1350))
            {
                RepeatBehavior = RepeatBehavior.Forever,
                EasingFunction = pulseEase,
            };
            var haloOpacityAnim = new DoubleAnimation(0.55, 0.0, TimeSpan.FromMilliseconds(1350))
            {
                RepeatBehavior = RepeatBehavior.Forever,
                EasingFunction = pulseEase,
            };
            HaloScale.BeginAnimation(ScaleTransform.ScaleXProperty, haloScaleAnim);
            HaloScale.BeginAnimation(ScaleTransform.ScaleYProperty, haloScaleAnim);
            StatusHalo.BeginAnimation(OpacityProperty, haloOpacityAnim);
        }
        else
        {
            HaloScale.BeginAnimation(ScaleTransform.ScaleXProperty, null);
            HaloScale.BeginAnimation(ScaleTransform.ScaleYProperty, null);
            StatusHalo.BeginAnimation(OpacityProperty, null);
            StatusHalo.Opacity = 0;
        }
    }

    private void AppendBubble(string role, string text)
    {
        var time = DateTime.Now.ToString("HH:mm:ss");
        var slideTransform = new TranslateTransform(0, 12);
        var border = new Border
        {
            CornerRadius = new CornerRadius(12),
            Padding = new Thickness(14, 10, 14, 10),
            Margin = new Thickness(0, 0, 0, 10),
            MaxWidth = 540,
            Opacity = 0,
            RenderTransform = slideTransform,
            HorizontalAlignment = role == "user" ? HorizontalAlignment.Right : HorizontalAlignment.Left,
            Background = role switch
            {
                "user" => (Brush)FindResource("AccentFillBrush"),
                "assistant" => (Brush)FindResource("CardElevatedBrush"),
                "action" => new SolidColorBrush(Color.FromArgb(0x88, 0x0E, 0x24, 0x38)),
                "error" => new SolidColorBrush(Color.FromRgb(0x3A, 0x1A, 0x1A)),
                _ => new SolidColorBrush(Color.FromRgb(0x18, 0x18, 0x1B)),
            },
            BorderBrush = (Brush)FindResource("HairlineBrush"),
            BorderThickness = new Thickness(0.5),
        };

        var sp = new StackPanel();
        var headerGrid = new Grid { Margin = new Thickness(0, 0, 0, 4) };
        var roleLabel = new TextBlock
        {
            Text = role switch
            {
                "user" => _t.RoleUser,
                "assistant" => _t.RoleAssistant,
                "error" => _t.RoleError,
                _ => _t.RoleSystem,
            },
            FontSize = 11,
            FontWeight = FontWeights.SemiBold,
            Foreground = role == "user"
                ? new SolidColorBrush(Color.FromArgb(0xDD, 0xFF, 0xFF, 0xFF))
                : (Brush)FindResource("LabelSecondaryBrush"),
            HorizontalAlignment = HorizontalAlignment.Left,
        };
        var timeLabel = new TextBlock
        {
            Text = time,
            FontSize = 10.5,
            FontFamily = new FontFamily("Consolas"),
            Foreground = role == "user"
                ? new SolidColorBrush(Color.FromArgb(0xAA, 0xFF, 0xFF, 0xFF))
                : (Brush)FindResource("LabelTertiaryBrush"),
            HorizontalAlignment = HorizontalAlignment.Right,
            Margin = new Thickness(16, 0, 0, 0),
        };
        headerGrid.Children.Add(roleLabel);
        headerGrid.Children.Add(timeLabel);

        var body = new TextBlock
        {
            Text = text,
            TextWrapping = TextWrapping.Wrap,
            FontSize = 13,
            LineHeight = 20,
            Foreground = role == "error"
                ? (Brush)FindResource("RedBrush")
                : (Brush)FindResource("LabelPrimaryBrush"),
        };
        sp.Children.Add(headerGrid);
        sp.Children.Add(body);
        border.Child = sp;

        FeedPanel.Children.Add(border);
        FeedScroll.ScrollToEnd();

        // iOS Messages-style spring entrance (fade + upward spring glide)
        var fadeIn = new DoubleAnimation(0, 1, TimeSpan.FromMilliseconds(180))
        {
            EasingFunction = new CubicEase { EasingMode = EasingMode.EaseOut },
        };
        var slideUp = new DoubleAnimation(12, 0, TimeSpan.FromMilliseconds(280))
        {
            EasingFunction = new BackEase { EasingMode = EasingMode.EaseOut, Amplitude = 0.24 },
        };
        border.BeginAnimation(OpacityProperty, fadeIn);
        slideTransform.BeginAnimation(TranslateTransform.YProperty, slideUp);
    }

    private void ClearFeedBtn_Click(object sender, RoutedEventArgs e) => FeedPanel.Children.Clear();

    private void OnClosing(object? sender, System.ComponentModel.CancelEventArgs e) => StopAll();
}

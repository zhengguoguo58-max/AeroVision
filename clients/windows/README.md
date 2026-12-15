# Freefall for Windows

> **Attribution**: Based on [walidboulanouar/freefall](https://github.com/walidboulanouar/freefall) (MIT License). Full Windows desktop support (WASAPI voice capture/playback, WinRT offline TTS, `Ctrl+Space` push-to-talk hotkey, system tray, capture-excluded transparent overlay, Windows Credential Manager, Win32 Job Object brain lifecycle, Drive consent dialog, and Windows 11 multi-thread background input support) was added in this fork. Original MIT copyright notice is preserved in [../../LICENSE](../../LICENSE).

The Windows client combines the shared Rust core (`../core`) with native Windows backends in a single binary (`freefall-windows.exe`) using zero extra third-party crates (`windows = "=0.62.2"` only).

> **Important — Client-Only Release Zip (Not Standalone)**:
> `Freefall-Windows-x64.zip` contains **only** the Windows client binary (`freefall-windows.exe`), `LICENSE`, `README-Windows.md`, and `SHA256SUMS.txt`. It does **not** bundle the Python Brain or a local Whisper server.
> - **Required (Python Brain)**: Install the Python backend from the repository (`uv venv .venv` + `uv pip install --python .venv\Scripts\python.exe -e .`), then either run `freefall-windows.exe` from the repo root, set `FREEFALL_PYTHON=<path-to-venv-python.exe>`, or start `freefall serve` yourself. (For a full MSI that bundles standalone CPython, see `packaging/build-msi.ps1` below.)
> - **Required for Voice STT (choose one)**: Either store a cloud STT API key via `--set-key` (`OPENAI_API_KEY` / `GEMINI_API_KEY` / `DEEPSEEK_API_KEY`), or install and run `whisper-server.exe` + `ggml-base.bin` locally on `127.0.0.1:8178` with `freefall serve --stt whisper-local`.

```powershell
# Desktop mode: tray icon + transparent capture-excluded status pill + Ctrl+Space voice + WinRT TTS + auto-managed local Brain
freefall-windows.exe --desktop [--mode dry-run|background|guide|drive] [--private APP] [--seconds N]

# Headless CLI mode (dry-run by default; --voice enables Ctrl+Space PTT; --speak enables offline TTS)
freefall-windows.exe [--brain ws://127.0.0.1:8765/v1/session] [--text "..."] [--voice] [--speak] [--overlay]
                     [--mode dry-run|background|guide] [--private APP] [--seconds N]

# Manage API keys in Windows Credential Manager (stdin only; never passed via CLI arguments or stored in plaintext)
freefall-windows.exe --list-keys
freefall-windows.exe --set-key OPENROUTER_API_KEY
freefall-windows.exe --delete-key OPENROUTER_API_KEY

# Offline fake backends (any OS: nothing captured or touched)
freefall-windows.exe --fake ...
```

Dry-run is the default. Full screen is the default capture scope; `--private APP` (e.g. `notepad`) binds the session to the topmost running instance of that app (pid plus process creation time). Windows draws its yellow capture border around what is shared. Pressing **Esc** once silences TTS/voice immediately; pressing **Esc twice** stops everything.

## What each part does

| Part | Windows API | Modules |
|---|---|---|
| Process identity, window list | `OpenProcess` + `GetProcessTimes`, `EnumWindows`, `IsWindowVisible`, `IsIconic`, `DWMWA_CLOAKED`, `DWMWA_EXTENDED_FRAME_BOUNDS` | `winlist.rs`, `win/probe.rs` |
| Capture (full screen & Private mode) | Windows.Graphics.Capture (`GraphicsCaptureItem`), D3D11 staging readback, WIC JPEG | `frame.rs`, `win/capture.rs`, `win/jpeg.rs` |
| Accessibility & secure fields | `IUIAutomation` (`ElementFromHandleBuildCache`); `UIA_IsPasswordPropertyId` cached and never read or acted on | `uia.rs`, `win/ax.rs` |
| Background input (Win11 multi-thread aware) | UIA patterns (`Invoke`, `Toggle`, `SelectionItem`, `ExpandCollapse`, `Value`, `SetFocus`) + `PostMessageW` with child-thread `GetGUIThreadInfo` enumeration and last-clicked child `HWND` memory (supports WinUI 3 apps such as Windows 11 Notepad `RichEditD2DPT`) | `background.rs`, `win/input.rs` |
| Drive input & consent | `SendInput` tagged with `EVENT_TAG`, modifier guard, `VkKeyScanExW` layout resolution, held-key release; unlocked in `--desktop` only after explicit Win32 `MessageBoxW` consent (defaults to No) | `keys.rs`, `win/input.rs`, `win/tray.rs` |
| Esc twice, takeover & Push-to-Talk | `WH_KEYBOARD_LL` and `WH_MOUSE_LL` on a dedicated thread; Esc silences speech, Esc twice kills session, `Ctrl+Space` drives Push-to-Talk down/up transitions | `hooks.rs`, `win/monitor.rs` |
| Microphone & Live playback | Shared-mode **WASAPI** (`IAudioCaptureClient` → 24 kHz mono PCM16 40 ms chunks; `IAudioRenderClient` with instant `flush()` barge-in) + `IPropertyStore` default device names | `audio.rs`, `win/audio.rs` |
| Offline TTS | WinRT `Windows.Media.SpeechSynthesis.SpeechSynthesizer` routed through `WasapiPlayer` for instant Esc/PTT interruption | `audio.rs`, `win/speech.rs` |
| Transparent overlay & system tray | `WS_EX_LAYERED \| WS_EX_TRANSPARENT \| WS_EX_TOPMOST \| WS_EX_NOACTIVATE` + `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` status pill; `Shell_NotifyIconW` tray menu | `win/overlay.rs`, `win/tray.rs` |
| API key storage & Brain lifecycle | **Windows Credential Manager** (`CredWriteW`/`CredReadW`/`CredDeleteW`) + **Win32 Job Object** (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) auto-reaping the local Python Brain on exit/crash | `win/cred.rs`, `win/brain.rs` |

Esc twice stops the session in every mode. Takeover (user input interrupting
the agent) applies while commands run or the agent holds a key or button,
and not in background or guide mode, as in the macOS app: the rest of the
batch never runs and held keys are let go.

Esc twice may not reach Freefall while a window running as administrator
has focus: Windows does not pass input meant for an elevated window to a
non-elevated process's hooks. Click a normal window first, or close the
terminal running `freefall-windows`. The client says so before the first frame.

Drive mode needs a consent UI the headless binary does not have, so
`freefall-windows` refuses `--mode drive` today (TODO in
`clients/core/src/runner.rs`). The drive fixes above are tested with fakes on
any OS and, on the Windows runner, by `tests/e2e_windows.rs`; none has run on
a real desktop yet.

The session sends `platform: "windows"` in `session.create`, so the brain plans
ctrl shortcuts (`cmd` is the Windows key there), the safety gate confirms
Shift+Delete and checks other combos for risk, and typed text goes through
the Windows shell deny rules.

Coordinates: the client is per-monitor DPI aware (v2), so global points are
physical pixels and every display reports scale 1. Display 1 is the primary
monitor.

## Tests

```
make test-windows      # every decision above, on any OS
make check-windows     # the real backends type-check for x86_64-pc-windows-msvc, warnings denied
make test-clients      # plus the real brain: tests/brain_platform.rs checks ctrl is planned for this client
```

`tests/e2e_windows.rs` runs on a real Windows desktop only (the
`windows-latest` CI job sets `FREEFALL_WINDOWS_E2E=1`): it starts the brain
with a scripted fake model and the fixture app (`src/bin/fixture.rs`: a Name
field, a Password field holding a known secret, a button), binds to the
fixture in Private mode, types into the field and presses the button through
UI Automation, and checks that the fixture saw the press, the secret never
appeared in any tree, every read and frame was the fixture's, a full-screen
frame is a JPEG of the primary display, and the hooks turn the user's Esc
twice into a stop while ignoring the agent's own tagged Esc.

## What has never run on real Windows

Everything under `src/win/`, the fixture app and `tests/e2e_windows.rs` have
only been type-checked (`make check-windows`); there was no Windows machine
and the `windows-latest` CI job is waiting on GitHub Actions billing. The
first run there is the real test of: capture (monitor and per-window, the
first-frame wait, resize handling), the WIC JPEG settings, the UIA cache
request and pattern calls, posted background messages, SendInput, the hooks,
the fixture's element numbering, and the MSI. The OS-neutral modules listed
above are fully tested on macOS.

## Packaging

`packaging/build-msi.ps1` builds `Freefall-<version>-x64.msi` (WiX 5, pinned):
the release client in `bin\` (added to PATH), a standalone CPython in
`brain\python\` checked against the SHA-256 you pass, the brain installed into
it from this checkout with its exactly pinned dependencies (wheels only), and
`freefall-brain.cmd` to start it on loopback. No path of the build machine
ships: the client is built with `--remap-path-prefix` for the checkout and
the cargo home, pip installs with `--no-compile`, `direct_url.json` and the
`Scripts\` launchers are removed, byte-code is compiled once with
`compileall -s <stage> -p brain\python --invalidation-mode unchecked-hash`,
the brain runs with `-B`, and the build fails if any staged file still names
the checkout, the stage folder or the cargo home. It builds a file; it does
not sign, upload or publish. The `windows-msi` CI job runs it when the
`FREEFALL_PY_URL` and `FREEFALL_PY_SHA256` repository variables are set.

```
pwsh clients/windows/packaging/build-msi.ps1 -PythonUrl <install_only archive URL> -PythonSha256 <hex>
```

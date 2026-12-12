# ClipBuffer

**Windows only** (Windows 10 / 11, 64-bit). Lightweight instant-replay clipper. It continuously records a target window
(default `Dolphin.exe`, or the foreground fullscreen/borderless game) into a RAM ring buffer of
already-encoded video and audio. Pressing the hotkey writes the last N seconds to an MP4 with no re-encode.

**Requirements:** a GPU with a hardware H.264 (or HEVC) encoder (AMD, NVIDIA or Intel; developed and tested on AMD only).
There is no software-encoder fallback.

- Capture: Windows.Graphics.Capture, GPU colour conversion, hardware H.264 (AMD AMF / any MFT).
- Audio: system output (WASAPI loopback) and microphone, mixed into one AAC track.
- UI: tray icon only. Right-click: Settings, Save, Open folder, Open settings file, Reload, Quit. Double-click saves.

## Install (download)
1. Download the latest `ClipBuffer-*-windows-x64.zip` from the **Releases** page and unzip it.
2. Right-click `install.ps1` > **Run with PowerShell** (or run `powershell -ExecutionPolicy Bypass -File install.ps1`).
   Windows SmartScreen may warn about an unsigned app; choose "More info" > "Run anyway".
3. ClipBuffer starts in the tray. Open **Settings...** from the tray icon, set your save folder and hotkey.

## Build from source
Requires [Rust](https://rustup.rs) and the Visual Studio C++ Build Tools (the "Desktop development with C++" workload).
```
cargo build --release
powershell -ExecutionPolicy Bypass -File assets\install.ps1
```

## Settings window
Tray icon > **Settings...** opens a small native window (created on demand, nothing running when closed):
hotkey (click the box and press the combo), clip length, save folder (Browse...), max folder size,
apps to record, fullscreen/borderless and whole-desktop fallbacks (with a choice of which monitor the
desktop fallback records), frame rate, quality, resolution cap, codec, show/hide mouse cursor,
audio sources/volumes/quality, and start-with-Windows. Save applies instantly (capture restarts).

## Run
`install.ps1` copies the exe to `%LOCALAPPDATA%\Programs\ClipBuffer`, creates Start Menu and Desktop shortcuts and starts it.
Right-click a shortcut > Pin to taskbar (Windows 10 doesn't allow scripts to pin). Launching it again while it's
running opens Settings. The tray/app icon comes from `assets\avatar.png` (regenerate `clipbuffer.ico` with `assets\make-icon.ps1`).
Default hotkey `Ctrl+Shift+C`. Config is created at `%APPDATA%\ClipBuffer\config.toml`
(use "Reload" in the tray menu after editing); log at `%APPDATA%\ClipBuffer\log.txt`.

## Config
| key | default | meaning |
|---|---|---|
| clip_seconds | 30 | length of saved clip |
| output_dir | Videos\Clips | where clips go |
| codec / fps / bitrate_kbps | h264 / 60 / 20000 | video encode |
| max_height | 0 | cap output height (0 = native) |
| capture_backend | `duplication` on Windows 10, `wgc` on Windows 11 (the setting marks the recommended one) | `duplication` = Desktop Duplication: no yellow border on Windows 10, but popups/overlays on top of the app and windows covering it are recorded; falls back to `wgc` if it cannot start. `wgc` = Windows Graphics Capture: records only the app window (no popups), but Windows 10 draws a yellow border while recording. Also selectable in Settings |
| capture_cursor | false | draw the mouse cursor in clips |
| notify_on_save | true | show a silent "Clip saved" notification (errors are always shown) |
| hotkey | ctrl+shift+C | save hotkey |
| max_folder_gb | | oldest clips deleted beyond this |
| target.processes | ["Dolphin.exe"] | apps to record |
| target.fallback_foreground | true | otherwise record the foreground fullscreen/borderless app |
| target.desktop_fallback | false | record a whole monitor when nothing else matches (never replaces a live window capture) |
| target.monitor | "primary" | monitor for the desktop fallback: `primary`, `foreground` (monitor of the app in front), or a device name like `\\.\DISPLAY2` |
| audio.system / microphone | true | sources |
| audio.system_gain / microphone_gain | 1.0 | volume multipliers |
| audio.bitrate_kbps | 192 | AAC bitrate |

`clipbuffer.exe --selftest [secs]` records the monitor to `%TEMP%\clipbuffer_selftest.mp4`.

## Known limitations
Exclusive-fullscreen games may not be capturable (use borderless); per-app audio isolation and HEVC are untested.
With `capture_backend = "wgc"`, Windows 10 draws a yellow border around the captured window (the "no border" request only works on Windows 11). The default Desktop Duplication backend has no border but records whatever is on screen over the app (turn on Focus Assist to avoid notification popups).

## Technical documentation

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for how the capture, encoding, audio and saving pipeline works and why it is designed this way.

## Checking performance

`tools\perfcheck.ps1` measures frame-time stutter (via PresentMon) and records a once-per-second system timeline: CPU use and clock, DPC/interrupt time, busiest processes, memory, disk latency, GPU use, and ping to your router and the internet. Afterwards it lines every hitch up with that timeline and ClipBuffer's log. Use it to compare sessions with ClipBuffer off and on, or with each capture method:

```powershell
.\tools\perfcheck.ps1 -Process "Game.exe" -Label clipbuffer-off -Seconds 600
.\tools\perfcheck.ps1 -Process "Game.exe" -Label clipbuffer-duplication -Seconds 600
.\tools\perfcheck.ps1 -Compare
```r

Files go to `%LOCALAPPDATA%\ClipBuffer\perf` (PresentMon is downloaded there once): a summary row per run, the frame-time CSV, the timeline CSV and a `_hitches.txt` report. `Cb3dGpuAvgPct` is ClipBuffer's share of the 3D engine the game also uses, while `CbEncoderPct` is the separate hardware encoder block.

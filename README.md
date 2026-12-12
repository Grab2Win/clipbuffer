# ClipBuffer

Lightweight instant-replay clipper for Windows 10/11. It continuously records a target window
(default `Dolphin.exe`, or the foreground fullscreen/borderless game) into a RAM ring buffer of
already-encoded video and audio. Pressing the hotkey writes the last N seconds to an MP4 with no re-encode.

- Capture: Windows.Graphics.Capture, GPU colour conversion, hardware H.264 (AMD AMF / any MFT).
- Audio: system output (WASAPI loopback) and microphone, mixed into one AAC track.
- UI: tray icon only. Right-click: Settings, Save, Open folder, Open settings file, Reload, Quit. Double-click saves.

## Settings window
Tray icon > **Settings...** opens a small native window (created on demand, nothing running when closed):
hotkey (click the box and press the combo), clip length, save folder (Browse...), max folder size,
apps to record, fullscreen/borderless and whole-desktop fallbacks (with a choice of which monitor the
desktop fallback records), frame rate, quality, resolution cap, codec, show/hide mouse cursor,
audio sources/volumes/quality, and start-with-Windows. Save applies instantly (capture restarts).

## Run
```
cargo build --release
powershell -ExecutionPolicy Bypass -File assets\install.ps1
```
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
| capture_cursor | false | draw the mouse cursor in clips |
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
Windows 10 draws a yellow border around windows captured with Windows.Graphics.Capture; the "no border" request only works on Windows 11.

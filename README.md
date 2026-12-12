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
apps to record, fullscreen/borderless and whole-desktop fallbacks, frame rate, quality, resolution cap,
codec, audio sources/volumes/quality, and start-with-Windows. Save applies instantly (capture restarts).

## Run
```
cargo build --release
target\release\clipbuffer.exe
```
Default hotkey `Ctrl+Alt+F9`. Config is created at `%APPDATA%\ClipBuffer\config.toml`
(use "Reload" in the tray menu after editing); log at `%APPDATA%\ClipBuffer\log.txt`.

## Config
| key | default | meaning |
|---|---|---|
| clip_seconds | 30 | length of saved clip |
| output_dir | Videos\Clips | where clips go |
| codec / fps / bitrate_kbps | h264 / 60 / 20000 | video encode |
| max_height | 0 | cap output height (0 = native) |
| hotkey | ctrl+alt+F9 | save hotkey |
| max_folder_gb | | oldest clips deleted beyond this |
| target.processes | ["Dolphin.exe"] | apps to record |
| target.fallback_foreground | true | otherwise record the foreground fullscreen/borderless app |
| target.desktop_fallback | false | record the whole primary monitor when nothing else matches (never replaces a live window capture) |
| audio.system / microphone | true | sources |
| audio.system_gain / microphone_gain | 1.0 | volume multipliers |
| audio.bitrate_kbps | 192 | AAC bitrate |

`clipbuffer.exe --selftest [secs]` records the monitor to `%TEMP%\clipbuffer_selftest.mp4`.

## Known limitations
Exclusive-fullscreen games may not be capturable (use borderless); per-app audio isolation and HEVC are untested.

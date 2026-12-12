# ClipBuffer architecture

Technical notes for contributors. For install and usage see the [README](../README.md); for manual
testing see [TESTPLAN.md](../TESTPLAN.md).

## Goals

1. **Lightweight**: low CPU and RAM, no impact on the game being recorded.
2. **Consistent**: runs unattended after setup; picks its target automatically.
3. **Quality**: constant-pace video (no dropped or uneven frames) and A/V in sync.

These drive the main design choice: **encode continuously on the GPU's hardware encoder and keep the
already-encoded packets in RAM**. Saving a clip copies packets into an MP4 (no re-encode, ~100 ms).

## Data flow

```
 target app/monitor
        |
        v
 [capture backend]  duplication.rs (Desktop Duplication)   BGRA GPU texture
                    or WGC in capture.rs (Windows.Graphics.Capture)
        |   (+ cursor.rs composites the pointer for Duplication)
        v
 [Converter]  encoder.rs: BGRA -> NV12, scale/letterbox, all on the GPU (D3D11 shaders)
        |
        v
 [Encoder]    encoder.rs: hardware H.264/HEVC MFT (AMD AMF on the dev machine), own thread
        |
        v
 [Ring]       ring.rs: rolling window of encoded packets   <---- [Audio] audio.rs: WASAPI
        |                                                         loopback + mic -> AAC
        |  hotkey
        v
 [mux]        mux.rs: last N seconds, starting at a keyframe -> MP4 (no re-encode)
```

Frames never leave the GPU until they are compressed packets, which is why CPU use stays at a few percent.

## Modules

| File | Responsibility |
| --- | --- |
| `main.rs` | Entry point, single-instance handling, `selftest`. |
| `app.rs` | Message-only main window, tray icon and menu, hotkey, 1 s poll timer, target selection (`find_target`), session lifecycle, `save_clip`, folder size trimming, log. |
| `config.rs` | `config.toml` model, defaults, load/save (`%APPDATA%\ClipBuffer`). |
| `settings.rs` | Native Win32 settings window, created on demand and destroyed on close. Includes the key-capture hook for the hotkey box and the capture-method descriptions (`BACKENDS`). |
| `capture.rs` | `Session` (one capture -> convert -> encode pipeline), `Source`, shared `State` (frame scheduling and submission), WGC backend, DD -> WGC fallback. |
| `duplication.rs` | Desktop Duplication backend thread. |
| `cursor.rs` | GPU cursor overlay used by Duplication. |
| `encoder.rs` | D3D11 device (`Gpu`), BGRA->NV12 `Converter`, hardware encoder thread, Annex B NAL splitting. |
| `audio.rs` | WASAPI system-output loopback and microphone, mixed to one AAC track. |
| `ring.rs` | Rolling packet buffer. |
| `mux.rs` | MP4 writer (Media Foundation, pass-through of encoded packets). |
| `hotkey.rs` | Parse and format hotkey strings. |

## Threads and clocks

- **Main thread**: Win32 message loop (tray, hotkey, settings, poll timer). Holds the `App` state.
- **Capture thread**: one per session (WGC frame-pool callback or the Duplication loop).
- **Encoder thread**: owns the encoder MFT. `submit` is non-blocking and drops a frame if the encoder is behind.
- **Audio thread(s)**: WASAPI capture, AAC encode, push into ring track 1.
- **Shared clock**: everything is stamped in QPC time converted to 100 ns units (`capture::qpc_100ns`).
  WGC `SystemRelativeTime`, Duplication `LastPresentTime` and WASAPI QPC positions are all on this clock,
  which is what keeps audio and video aligned when muxing.

## Target selection (`app.rs`)

Polled every second. Priority order:

1. First process in `target.processes` (exact exe name match, e.g. `Slippi Dolphin.exe`) that has a visible window.
2. If `target.fallback_foreground` is on, the foreground fullscreen/game window.
3. If `target.desktop_fallback` is on, the whole monitor chosen by `target.monitor`
   (`primary`, `foreground`, or a device name such as `\\.\DISPLAY2`).

When the winner changes, the session is torn down and rebuilt. The output **canvas** is fixed per monitor
(`canvas_for_monitor`, optionally height-capped by `max_height`) so the stream resolution never changes
when a game switches between windowed and fullscreen; sources are letterboxed into it on the GPU.

## Capture backends

Selected by `capture_backend`. The default and the "(recommended)" tag in Settings come from the Windows build (`config::recommended_backend`, one `RtlGetVersion` call outside the capture path): `duplication` below build 22000 (Windows 10 always draws the WGC border), `wgc` on Windows 11. `Session::start` tries Duplication first and falls
back to WGC if it fails to start (`start()` waits up to 5 s for init).

### Windows.Graphics.Capture (`wgc`)
- Captures just the target window. Delivers a frame **every monitor refresh** (165/s here).
- Windows 10 always draws a **yellow capture border** around the window; `SetIsBorderRequired(false)`
  is ignored before Windows 11. This is the reason Duplication exists.

### Desktop Duplication (`duplication`)
- Records the whole monitor, **cropped** to the window's client rect (`crop()`), so there is no border.
  Consequence: anything on top of the app (notifications, other windows) is recorded too. Focus Assist
  mitigates popups. A minimized window yields no crop and nothing is emitted.
- Needs the capture device to be on the same GPU as the output (fine on a single-GPU machine).
- Only delivers a frame **when content changes**, and never draws the cursor.
- Handles `DXGI_ERROR_ACCESS_LOST` (mode changes, secure desktop) by reopening every 250 ms, and reopens
  if the window moves to another monitor.

### Pacing (important)
At 60 fps content on a 165 Hz display, DD frames arrive irregularly (~18 ms / 12 ms alternating). Picking
output frames by arrival time produced 25 ms gaps. The fix: every new DD frame is copied into a persistent
`base` texture, and a **fixed timer** (`tick`, step = frame duration) emits frames from `base`. The
`AcquireNextFrame` timeout is the time to the next tick. If more than 4 frames behind, the tick resyncs;
at most 3 catch-up pushes per loop. Result: ~99.8% of gaps exactly 16.7 ms, matching WGC.

WGC output is paced by `State::due()` / `push()` in `capture.rs`: frames are picked on the target fps
schedule from the refresh-rate stream and stamped on the even schedule (kept within a fraction of an
interval of real capture time). A heartbeat repeats the last frame after 2 s of silence so static scenes
still produce a continuous stream.

### Cursor (`cursor.rs`)
- Compiles a small HLSL shader at runtime (D3DCompile) and draws an alpha-blended quad into the output.
- Converts DD pointer shapes (monochrome, colour, masked colour) to straight-alpha BGRA.
- DD only reports the shape on change, so if none is known (cursor steady at start) it reads the system
  cursor via GDI (`set_shape_from_system`, retried at most once per second).
- `PointerPosition` is relative to the output's top-left. The quad needs `CULL_NONE` (winding).

## Video encoding (`encoder.rs`)
- Hardware MFT, H.264 (default) or HEVC (`codec`), constant frame rate (`fps`, default 60),
  `bitrate_kbps` (default 20000).
- `Converter` does BGRA -> NV12 with scaling/letterboxing on the GPU, so no readback.
- Output is Annex B; `split_nals` strips start codes for the MP4 sample format. Keyframes occur regularly
  so a clip can start at one.

## Audio (`audio.rs`)
- 48 kHz stereo. System output via WASAPI loopback of the default render device, plus the default microphone,
  each with its own gain, mixed to a single AAC track (`audio.bitrate_kbps`, snapped to 96/128/160/192).
- Silent periods (loopback delivers nothing when nothing plays) are padded with zeros against the
  expected sample position so the track stays continuous; large drift triggers a resync (`RESYNC`).

## Ring buffer and saving
- `Ring` holds encoded packets per track (0 = video, others = audio) for `clip_seconds`.
  Memory is about bitrate x window (~75 MB for 30 s at 20 Mbps).
- `Ring::last(seconds)` returns media starting at a keyframe, so clips never begin on a broken frame.
- `save_clip` (hotkey or tray) runs `mux` to write `<label>_<timestamp>.mp4` into `output_dir`, then
  optionally trims the oldest clips when the folder exceeds `max_folder_gb`.

## Settings window and config
- `config.toml` is the source of truth; the Settings window edits it via `collect()` and triggers
  `ID_RELOAD`.
- The window is plain Win32 (no UI framework) and is destroyed when closed, so it costs nothing idle.
- Opening a second instance forwards `ID_SETTINGS` to the running one instead of starting another.
- Files: `%APPDATA%\ClipBuffer\config.toml` and `log.txt`.

## Build and release
- Rust 2024, `windows` crate 0.101. `cargo build --release`.
- `assets\install.ps1` installs to `%LOCALAPPDATA%\Programs\ClipBuffer`.
- Pushing an annotated tag `vX.Y.Z` runs `.github\workflows\release.yml`, which builds and publishes
  `ClipBuffer-vX.Y.Z-windows-x64.zip`. Keep the `Cargo.toml` version in step with the tag.

## Known gotchas
- Process matching compares the **full exe name** (`Dolphin.exe` does not match `Slippi Dolphin.exe`).
- Force-killing the app leaves ghost tray icons until hovered; quit from the tray menu.
- Cursor tests: SDL/ffplay hides the cursor after ~1 s idle; test with Notepad or a desktop recording.
- Untested: exclusive fullscreen with Duplication, HDR or rotated displays, non-AMD GPUs.

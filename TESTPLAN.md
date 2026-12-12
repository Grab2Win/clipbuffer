# ClipBuffer test plan (draft)

For every case: start ClipBuffer, trigger the scenario for 60+ s with audible game/video sound, press the hotkey,
then check the clip (plays, ~clip_seconds long, correct resolution, video+audio in sync, mic audible).
Record CPU %, RAM (Task Manager > Details) and any in-game frame drops, and compare with AMD ReLive.

## Capture targets (minimum)
| # | Scenario | Setup | Expected |
|---|---|---|---|
| 1 | Borderless fullscreen app | Dolphin (borderless) or a Steam game in borderless; `Dolphin.exe` in Apps | Auto-captured at its resolution; no black frames; clip OK |
| 2 | Exclusive fullscreen app | A game in true fullscreen | Captured, or a documented failure with a fallback (use borderless) |
| 3 | Regular desktop | Tick "Record the whole desktop", no other target running | Whole monitor recorded; a later game replaces the desktop session |
| 4 | Windowed app | Dolphin windowed; also Notepad as a static-content case | Captured; static window still produces a valid clip |
| 5 | Windowed to fullscreen toggle mid-session | Toggle during capture | Stream keeps working; clip spans the switch |
| 6 | Alt-tab away and back | Game running, alt-tab to the desktop | Game session is kept (desktop fallback must not replace it) |
| 7 | Target closes | Quit the game, then press hotkey | Last seconds are still savable |
| 8 | Relaunch target | Close and reopen the game | Capture resumes without user action |

## Settings / UI
| # | Scenario | Expected |
|---|---|---|
| 9 | Change hotkey, Save | New hotkey works immediately; old one no longer does |
| 10 | Hotkey already used by another app | Warning balloon; tray "Save" still works |
| 11 | Change save folder (Browse...) | Next clip lands there; invalid folder shows an error |
| 12 | Clip length 10 / 30 / 120 s | Clip length matches; RAM use scales as expected |
| 13 | Audio: system only / mic only / both / off | Tracks present as configured; volumes respected |
| 14 | Start with Windows | Starts after sign-in, tray icon present |
| 15 | Max folder size | Oldest clips deleted past the limit |

## Reliability and performance
| # | Scenario | Expected |
|---|---|---|
| 16 | 2+ hour soak | No memory growth, no capture stall, clip still valid at the end |
| 17 | Sleep/resume, lock screen, monitor change | Recovers automatically |
| 18 | Default audio device change (headset unplug) | Audio follows the new device |
| 19 | Resource comparison vs AMD ReLive in the same game | Lower CPU/RAM, no extra frame drops |
| 20 | 60 vs 120 fps, 1080p vs native | Quality/cost trade-off recorded |
| 21 | HEVC codec | Plays in your usual players |

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Seconds of history kept in RAM and saved on hotkey.
    pub clip_seconds: u32,
    /// Folder clips are written to.
    pub output_dir: PathBuf,
    /// "h264" or "hevc".
    pub codec: String,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// Max capture height; larger sources are downscaled on the GPU (0 = native).
    pub max_height: u32,
    /// Draw the mouse cursor in clips.
    pub capture_cursor: bool,
    /// How the screen is captured: "duplication" (Desktop Duplication: no capture border on Windows 10,
    /// records the whole monitor cropped to the app) or "wgc" (Windows Graphics Capture: records only the
    /// app's window, but Windows 10 draws a yellow border around it). Duplication falls back to wgc if it can't start.
    pub capture_backend: String,
    /// Show a (silent) "Clip saved" notification after each clip. Errors are always shown.
    pub notify_on_save: bool,
    /// Hotkey: modifiers like "ctrl+alt" plus a key like "F9".
    pub hotkey: String,
    /// What to record.
    pub target: Target,
    pub audio: Audio,
    /// Delete the oldest clips when the folder exceeds this size (0 = never).
    pub max_folder_gb: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Target {
    /// Executable names to record, in priority order (e.g. "Dolphin.exe").
    /// The first one that has a visible window is captured automatically.
    pub processes: Vec<String>,
    /// If no listed process is running, record the foreground fullscreen/game window.
    pub fallback_foreground: bool,
    /// If nothing else matches, record the whole primary monitor (the desktop).
    pub desktop_fallback: bool,
    /// Which monitor the desktop fallback records: "primary", "foreground" (monitor of the
    /// app in front when recording starts) or a device name such as "\\.\DISPLAY2".
    pub monitor: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Audio {
    /// Capture everything playing through the default output device.
    pub system: bool,
    /// Capture the default microphone.
    pub microphone: bool,
    pub system_gain: f32,
    pub microphone_gain: f32,
    /// Snapped to the nearest AAC-supported value (96/128/160/192).
    pub bitrate_kbps: u32,
}

#[repr(C)]
struct OsVersionInfo {
    size: u32,
    major: u32,
    minor: u32,
    build: u32,
    platform: u32,
    csd: [u16; 128],
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn RtlGetVersion(info: *mut OsVersionInfo) -> i32;
}

/// Windows build number (19045 on Windows 10 22H2, 22000+ on Windows 11).
fn windows_build() -> u32 {
    let mut v = OsVersionInfo { size: std::mem::size_of::<OsVersionInfo>() as u32, major: 0, minor: 0, build: 0, platform: 0, csd: [0; 128] };
    unsafe { RtlGetVersion(&mut v) };
    v.build
}

/// Windows 11 can capture a window without the border, so window capture is the better fit there;
/// Windows 10 always draws the border, so Desktop Duplication is.
pub fn recommended_backend() -> &'static str {
    if windows_build() >= 22000 { "wgc" } else { "duplication" }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            clip_seconds: 30,
            output_dir: videos_dir().join("Clips"),
            codec: "h264".into(),
            fps: 60,
            bitrate_kbps: 20_000,
            max_height: 0,
            capture_cursor: false,
            capture_backend: recommended_backend().into(),
            notify_on_save: true,
            hotkey: "ctrl+shift+C".into(),
            target: Target::default(),
            audio: Audio::default(),
            max_folder_gb: 0,
        }
    }
}

impl Default for Target {
    fn default() -> Self {
        Self { processes: vec!["Dolphin.exe".into()], fallback_foreground: true, desktop_fallback: false, monitor: "primary".into() }
    }
}

impl Default for Audio {
    fn default() -> Self {
        Self { system: true, microphone: true, system_gain: 1.0, microphone_gain: 1.0, bitrate_kbps: 192 }
    }
}

fn videos_dir() -> PathBuf {
    std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default().join("Videos")
}

pub fn config_path() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_default();
    base.join("ClipBuffer").join("config.toml")
}

impl Config {
    pub fn save(&self) -> Result<()> {
        let path = config_path();
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, toml::to_string_pretty(self)?).with_context(|| format!("writing {}", path.display()))
    }

    /// Loads the config, writing a commented default file on first run.
    pub fn load() -> Result<Self> {
        let path = config_path();
        if !path.exists() {
            let cfg = Config::default();
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(&path, toml::to_string_pretty(&cfg)?)?;
            return Ok(cfg);
        }
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }
}

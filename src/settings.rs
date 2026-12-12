//! Native Win32 settings window. Created on demand and destroyed on close, so it costs nothing while idle.

use crate::app;
use crate::config::Config;
use crate::hotkey;
use anyhow::{Context, Result, bail};
use std::cell::RefCell;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::*;
use windows::Win32::UI::Controls::{ICC_HOTKEY_CLASS, INITCOMMONCONTROLSEX, InitCommonControlsEx};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

const ID_BROWSE: usize = 2001;
const IDOK: usize = 1;
const IDCANCEL: usize = 2;
const HKM_SETHOTKEY: u32 = WM_USER + 1;
const HKM_GETHOTKEY: u32 = WM_USER + 2;

const FPS: [u32; 4] = [24, 30, 60, 120];
const HEIGHTS: [(u32, &str); 5] = [(0, "Native (no scaling)"), (1440, "1440p"), (1080, "1080p"), (720, "720p"), (480, "480p")];
const CODECS: [(&str, &str); 2] = [("h264", "H.264 (most compatible)"), ("hevc", "HEVC (smaller files)")];
const ABR: [u32; 4] = [96, 128, 160, 192];
const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");

#[derive(Clone, Copy)]
struct Ui {
    win: HWND,
    hotkey: HWND,
    secs: HWND,
    folder: HWND,
    max_gb: HWND,
    apps: HWND,
    fg: HWND,
    desktop: HWND,
    fps: HWND,
    mbps: HWND,
    height: HWND,
    codec: HWND,
    sys: HWND,
    sys_vol: HWND,
    mic: HWND,
    mic_vol: HWND,
    abr: HWND,
    autostart: HWND,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
    static FONT: RefCell<HFONT> = const { RefCell::new(HFONT(std::ptr::null_mut())) };
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Lets Tab/Enter/Esc work in the settings window; call from the main message loop.
pub fn is_dialog_message(msg: &MSG) -> bool {
    match UI.with(|u| *u.borrow()) {
        Some(ui) => unsafe { IsDialogMessageW(ui.win, msg).as_bool() },
        None => false,
    }
}

pub fn open(parent: HWND) {
    unsafe {
        if let Some(ui) = UI.with(|u| *u.borrow()) {
            let _ = ShowWindow(ui.win, SW_RESTORE);
            let _ = SetForegroundWindow(ui.win);
            return;
        }
        let Some(cfg) = app::current_config() else { return };
        if let Err(e) = create(parent, &cfg) {
            app::log(&format!("settings window failed: {e:#}"));
        }
    }
}

struct Builder {
    parent: HWND,
    font: HFONT,
}

impl Builder {
    unsafe fn add(&self, class: PCWSTR, text: &str, style: u32, ex: u32, x: i32, y: i32, wd: i32, h: i32, id: usize) -> HWND {
        unsafe {
            let t = wide(text);
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(ex),
                class,
                PCWSTR(t.as_ptr()),
                WINDOW_STYLE(style | WS_CHILD.0 | WS_VISIBLE.0),
                x,
                y,
                wd,
                h,
                Some(self.parent),
                Some(HMENU(id as _)),
                Some(hinst.into()),
                None,
            )
            .unwrap_or_default();
            SendMessageW(hwnd, WM_SETFONT, Some(WPARAM(self.font.0 as usize)), Some(LPARAM(1)));
            hwnd
        }
    }
    unsafe fn label(&self, text: &str, x: i32, y: i32, wd: i32) {
        unsafe { self.add(w!("STATIC"), text, 0, 0, x, y + 3, wd, 18, 0) };
    }
    unsafe fn edit(&self, text: &str, x: i32, y: i32, wd: i32, number: bool) -> HWND {
        let style = WS_TABSTOP.0 | ES_AUTOHSCROLL as u32 | if number { ES_NUMBER as u32 } else { 0 };
        unsafe { self.add(w!("EDIT"), text, style, WS_EX_CLIENTEDGE.0, x, y, wd, 23, 0) }
    }
    unsafe fn check(&self, text: &str, on: bool, x: i32, y: i32, wd: i32) -> HWND {
        unsafe {
            let h = self.add(w!("BUTTON"), text, WS_TABSTOP.0 | BS_AUTOCHECKBOX as u32, 0, x, y, wd, 20, 0);
            SendMessageW(h, BM_SETCHECK, Some(WPARAM(on as usize)), Some(LPARAM(0)));
            h
        }
    }
    unsafe fn combo(&self, items: &[String], sel: usize, x: i32, y: i32, wd: i32) -> HWND {
        unsafe {
            let h = self.add(w!("COMBOBOX"), "", WS_TABSTOP.0 | WS_VSCROLL.0 | CBS_DROPDOWNLIST as u32, 0, x, y, wd, 200, 0);
            for it in items {
                let t = wide(it);
                SendMessageW(h, CB_ADDSTRING, Some(WPARAM(0)), Some(LPARAM(t.as_ptr() as isize)));
            }
            SendMessageW(h, CB_SETCURSEL, Some(WPARAM(sel)), Some(LPARAM(0)));
            h
        }
    }
    unsafe fn group(&self, text: &str, y: i32, h: i32) {
        unsafe { self.add(w!("BUTTON"), text, BS_GROUPBOX as u32, 0, 8, y, 464, h, 0) };
    }
}

fn nearest<T: Copy + Into<i64>>(list: &[T], v: i64) -> usize {
    list.iter().enumerate().min_by_key(|(_, x)| ((**x).into() - v).abs()).map(|(i, _)| i).unwrap_or(0)
}

unsafe fn create(parent: HWND, cfg: &Config) -> Result<()> {
    unsafe {
        let _ = InitCommonControlsEx(&INITCOMMONCONTROLSEX { dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32, dwICC: ICC_HOTKEY_CLASS });
        let hinst = GetModuleHandleW(None)?;
        let class = w!("ClipBufferSettings");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hIcon: app::app_icon(),
            hbrBackground: HBRUSH((COLOR_BTNFACE.0 + 1) as usize as _),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let font = FONT.with(|f| {
            if f.borrow().0.is_null() {
                *f.borrow_mut() = CreateFontW(-15, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe UI"));
            }
            *f.borrow()
        });

        let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let (cw, ch) = (480, 662);
        let mut r = RECT { left: 0, top: 0, right: cw, bottom: ch };
        let _ = AdjustWindowRect(&mut r, style, false);
        let (ww, wh) = (r.right - r.left, r.bottom - r.top);
        let x = (GetSystemMetrics(SM_CXSCREEN) - ww) / 2;
        let y = ((GetSystemMetrics(SM_CYSCREEN) - wh) / 2).max(0);
        let win = CreateWindowExW(Default::default(), class, w!("ClipBuffer Settings"), style, x, y, ww, wh, None, None, Some(hinst.into()), None)?;
        let _ = parent;

        let b = Builder { parent: win, font };
        let (lx, cx) = (24, 200);

        b.group("Clipping", 6, 150);
        b.label("Save hotkey", lx, 28, 170);
        let hk = b.add(w!("msctls_hotkey32"), "", WS_TABSTOP.0, WS_EX_CLIENTEDGE.0, cx, 28, 200, 23, 0);
        if let Ok((m, vk)) = hotkey::parse(&cfg.hotkey) {
            let mut hm = 0u16;
            if m.0 & MOD_SHIFT_BIT != 0 { hm |= 1; }
            if m.0 & MOD_CONTROL_BIT != 0 { hm |= 2; }
            if m.0 & MOD_ALT_BIT != 0 { hm |= 4; }
            SendMessageW(hk, HKM_SETHOTKEY, Some(WPARAM(((hm << 8) | (vk & 0xff)) as usize)), Some(LPARAM(0)));
        }
        b.label("Clip length (seconds)", lx, 58, 170);
        let secs = b.edit(&cfg.clip_seconds.to_string(), cx, 58, 70, true);
        b.label("Save clips to", lx, 88, 170);
        let folder = b.edit(&cfg.output_dir.to_string_lossy(), cx, 88, 170, false);
        b.add(w!("BUTTON"), "Browse...", WS_TABSTOP.0 | BS_PUSHBUTTON as u32, 0, 378, 87, 82, 25, ID_BROWSE);
        b.label("Max folder size (GB)", lx, 118, 170);
        let max_gb = b.edit(&cfg.max_folder_gb.to_string(), cx, 118, 70, true);
        b.label("0 = never delete old clips", 280, 118, 180);

        b.group("What to record", 162, 128);
        b.label("Apps to record", lx, 184, 170);
        let apps = b.edit(&cfg.target.processes.join(", "), cx, 184, 260, false);
        b.label("Program names separated by commas, e.g. Dolphin.exe, game.exe", lx, 210, 440);
        let fg = b.check("Also record any fullscreen / borderless app that is in front", cfg.target.fallback_foreground, lx, 236, 440);
        let desktop = b.check("Record the whole desktop when nothing else matches", cfg.target.desktop_fallback, lx, 260, 440);

        b.group("Video", 296, 156);
        b.label("Frame rate", lx, 318, 170);
        let fps = b.combo(&FPS.map(|f| format!("{f} fps")), nearest(&FPS, cfg.fps as i64), cx, 318, 140);
        b.label("Quality (video Mbps)", lx, 348, 170);
        let mbps = b.edit(&(cfg.bitrate_kbps / 1000).max(1).to_string(), cx, 348, 70, true);
        b.label("higher = sharper, bigger files", 280, 348, 180);
        b.label("Max resolution", lx, 378, 170);
        let hsel = HEIGHTS.iter().position(|(h, _)| *h == cfg.max_height).unwrap_or(0);
        let height = b.combo(&HEIGHTS.map(|(_, n)| n.to_string()), hsel, cx, 378, 200);
        b.label("Video codec", lx, 408, 170);
        let csel = CODECS.iter().position(|(c, _)| c.eq_ignore_ascii_case(&cfg.codec)).unwrap_or(0);
        let codec = b.combo(&CODECS.map(|(_, n)| n.to_string()), csel, cx, 408, 200);

        b.group("Audio", 460, 120);
        let sys = b.check("Game / system audio", cfg.audio.system, lx, 482, 170);
        b.label("Volume %", 330, 480, 70);
        let sys_vol = b.edit(&((cfg.audio.system_gain * 100.0).round() as u32).to_string(), 405, 480, 55, true);
        let mic = b.check("Microphone", cfg.audio.microphone, lx, 512, 170);
        b.label("Volume %", 330, 510, 70);
        let mic_vol = b.edit(&((cfg.audio.microphone_gain * 100.0).round() as u32).to_string(), 405, 510, 55, true);
        b.label("Audio quality (kbps)", lx, 542, 170);
        let abr = b.combo(&ABR.map(|a| a.to_string()), nearest(&ABR, cfg.audio.bitrate_kbps as i64), cx, 542, 100);

        let autostart = b.check("Start ClipBuffer when I sign in to Windows", autostart_enabled(), lx, 590, 440);

        b.add(w!("BUTTON"), "Save", WS_TABSTOP.0 | BS_DEFPUSHBUTTON as u32, 0, 292, 622, 85, 28, IDOK);
        b.add(w!("BUTTON"), "Cancel", WS_TABSTOP.0 | BS_PUSHBUTTON as u32, 0, 385, 622, 85, 28, IDCANCEL);

        UI.with(|u| {
            *u.borrow_mut() = Some(Ui { win, hotkey: hk, secs, folder, max_gb, apps, fg, desktop, fps, mbps, height, codec, sys, sys_vol, mic, mic_vol, abr, autostart });
        });
        let _ = ShowWindow(win, SW_SHOW);
        let _ = SetForegroundWindow(win);
        Ok(())
    }
}

// RegisterHotKey modifier bits (MOD_ALT=1, MOD_CONTROL=2, MOD_SHIFT=4).
const MOD_ALT_BIT: u32 = 1;
const MOD_CONTROL_BIT: u32 = 2;
const MOD_SHIFT_BIT: u32 = 4;

unsafe fn text(h: HWND) -> String {
    unsafe {
        let mut buf = [0u16; 1024];
        let n = GetWindowTextW(h, &mut buf);
        String::from_utf16_lossy(&buf[..n.max(0) as usize]).trim().to_string()
    }
}

unsafe fn checked(h: HWND) -> bool {
    unsafe { SendMessageW(h, BM_GETCHECK, Some(WPARAM(0)), Some(LPARAM(0))).0 == 1 }
}

unsafe fn selected(h: HWND) -> usize {
    unsafe { SendMessageW(h, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0.max(0) as usize }
}

fn num(s: &str, name: &str, lo: u32, hi: u32) -> Result<u32> {
    let v: u32 = s.parse().with_context(|| format!("{name} must be a number"))?;
    if !(lo..=hi).contains(&v) {
        bail!("{name} must be between {lo} and {hi}");
    }
    Ok(v)
}

unsafe fn collect(ui: &Ui) -> Result<Config> {
    unsafe {
        let mut cfg = app::current_config().unwrap_or_default();
        let hk = SendMessageW(ui.hotkey, HKM_GETHOTKEY, Some(WPARAM(0)), Some(LPARAM(0))).0 as u32;
        let (vk, hm) = ((hk & 0xff) as u16, (hk >> 8) & 0xff);
        if vk == 0 {
            bail!("Click the hotkey box and press the key combination you want.");
        }
        cfg.hotkey = hotkey::format(hm & 2 != 0, hm & 4 != 0, hm & 1 != 0, false, vk);

        cfg.clip_seconds = num(&text(ui.secs), "Clip length", 5, 600)?;
        let folder = text(ui.folder);
        if folder.is_empty() {
            bail!("Choose a folder to save clips to.");
        }
        cfg.output_dir = folder.into();
        std::fs::create_dir_all(&cfg.output_dir).with_context(|| format!("Can't use folder {}", cfg.output_dir.display()))?;
        cfg.max_folder_gb = num(&text(ui.max_gb), "Max folder size", 0, 100_000)?;

        cfg.target.processes = text(ui.apps).split([',', ';']).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        cfg.target.fallback_foreground = checked(ui.fg);
        cfg.target.desktop_fallback = checked(ui.desktop);
        if cfg.target.processes.is_empty() && !cfg.target.fallback_foreground && !cfg.target.desktop_fallback {
            bail!("Nothing is selected to record. Add an app, or tick one of the options.");
        }

        cfg.fps = FPS[selected(ui.fps).min(FPS.len() - 1)];
        cfg.bitrate_kbps = num(&text(ui.mbps), "Quality", 1, 200)? * 1000;
        cfg.max_height = HEIGHTS[selected(ui.height).min(HEIGHTS.len() - 1)].0;
        cfg.codec = CODECS[selected(ui.codec).min(CODECS.len() - 1)].0.to_string();

        cfg.audio.system = checked(ui.sys);
        cfg.audio.microphone = checked(ui.mic);
        cfg.audio.system_gain = num(&text(ui.sys_vol), "Game audio volume", 0, 400)? as f32 / 100.0;
        cfg.audio.microphone_gain = num(&text(ui.mic_vol), "Microphone volume", 0, 400)? as f32 / 100.0;
        cfg.audio.bitrate_kbps = ABR[selected(ui.abr).min(ABR.len() - 1)];
        Ok(cfg)
    }
}

unsafe fn save(ui: &Ui, parent: HWND) {
    unsafe {
        let result = collect(ui).and_then(|cfg| {
            cfg.save()?;
            set_autostart(checked(ui.autostart))?;
            Ok(())
        });
        match result {
            Ok(()) => {
                let _ = PostMessageW(Some(parent), WM_COMMAND, WPARAM(app::ID_RELOAD), LPARAM(0));
                let _ = DestroyWindow(ui.win);
            }
            Err(e) => {
                let msg = wide(&format!("{e:#}"));
                MessageBoxW(Some(ui.win), PCWSTR(msg.as_ptr()), w!("ClipBuffer"), MB_OK | MB_ICONWARNING);
            }
        }
    }
}

unsafe fn browse(ui: &Ui) {
    unsafe {
        let pick = || -> windows::core::Result<String> {
            let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            dlg.SetOptions(dlg.GetOptions()? | FOS_PICKFOLDERS)?;
            dlg.SetTitle(w!("Choose where clips are saved"))?;
            dlg.Show(Some(ui.win))?;
            let item = dlg.GetResult()?;
            let p = item.GetDisplayName(SIGDN_FILESYSPATH)?;
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as _));
            Ok(s)
        };
        if let Ok(p) = pick() {
            if !p.is_empty() {
                let w = wide(&p);
                let _ = SetWindowTextW(ui.folder, PCWSTR(w.as_ptr()));
            }
        }
    }
}

fn autostart_enabled() -> bool {
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, None, KEY_QUERY_VALUE, &mut key).is_err() {
            return false;
        }
        let r = RegQueryValueExW(key, w!("ClipBuffer"), None, None, None, None);
        let _ = RegCloseKey(key);
        r.is_ok()
    }
}

fn set_autostart(on: bool) -> Result<()> {
    unsafe {
        let mut key = HKEY::default();
        RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, None, KEY_SET_VALUE, &mut key).ok().context("opening startup registry key")?;
        let r = if on {
            let exe = std::env::current_exe()?;
            let cmd = wide(&format!("\"{}\"", exe.display()));
            let bytes = std::slice::from_raw_parts(cmd.as_ptr() as *const u8, cmd.len() * 2);
            RegSetValueExW(key, w!("ClipBuffer"), None, REG_SZ, Some(bytes))
        } else {
            let r = RegDeleteValueW(key, w!("ClipBuffer"));
            if r == ERROR_FILE_NOT_FOUND { ERROR_SUCCESS } else { r }
        };
        let _ = RegCloseKey(key);
        r.ok().context("updating startup entry")
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_COMMAND => {
                let ui = UI.with(|u| *u.borrow());
                if let Some(ui) = ui {
                    match wparam.0 & 0xffff {
                        IDOK => {
                            let parent = app::main_window();
                            save(&ui, parent);
                        }
                        IDCANCEL => {
                            let _ = DestroyWindow(hwnd);
                        }
                        ID_BROWSE => browse(&ui),
                        _ => {}
                    }
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                UI.with(|u| u.borrow_mut().take());
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

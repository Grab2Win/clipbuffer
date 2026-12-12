//! Native Win32 settings window. Created on demand and destroyed on close, so it costs nothing while idle.

use crate::app;
use crate::config::Config;
use crate::hotkey;
use anyhow::{Context, Result, bail};
use std::cell::RefCell;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, GetKeyState, SetFocus};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

const ID_BROWSE: usize = 2001;
const IDOK: usize = 1;
const IDCANCEL: usize = 2;
const WM_PICKED: u32 = WM_APP + 10;
const WM_GETDLGCODE: u32 = 0x0087;
const DLGC_WANTALLKEYS: isize = 0x0004;

const FPS: [u32; 4] = [24, 30, 60, 120];
const HEIGHTS: [(u32, &str); 5] = [(0, "Native (no scaling)"), (1440, "1440p"), (1080, "1080p"), (720, "720p"), (480, "480p")];
const CODECS: [(&str, &str); 2] = [("h264", "H.264 (most compatible)"), ("hevc", "HEVC (smaller files)")];
const ABR: [u32; 4] = [96, 128, 160, 192];
const BACKENDS: [(&str, &str, &str); 2] = [
    (
        "duplication",
        "Duplication",
        "No yellow border on Windows 10, same low CPU/GPU use.\r\nRecords the app's area of the screen, so popups, notifications and overlays that appear on top of it are recorded too, and a window covering the app is recorded instead. Focus Assist avoids most popups.\r\nFalls back to window capture if it can't start.",
    ),
    (
        "wgc",
        "Graphics Capture",
        "Records only the app's own window: popups, notifications and windows covering it never appear in clips.\r\nWindows 10 draws a yellow border around the captured window while recording and it can't be turned off; Windows 11 has no border.",
    ),
];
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
    monitor: HWND,
    cursor: HWND,
    notify: HWND,
    backend: HWND,
    backend_desc: HWND,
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
    static HOTKEY_SPEC: RefCell<String> = const { RefCell::new(String::new()) };
    static MONITOR_VALUES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

thread_local! {
    static HOOK: std::cell::Cell<HHOOK> = const { std::cell::Cell::new(HHOOK(std::ptr::null_mut())) };
    static HOOK_TARGET: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    static HOOK_MODS: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

/// While the hotkey box is focused, a low-level hook sees keys before other apps' global hotkeys can swallow them.
unsafe fn install_hook(target: HWND) {
    unsafe {
        remove_hook();
        HOOK_TARGET.with(|t| t.set(target.0 as isize));
        HOOK_MODS.with(|m| m.set(0));
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        if let Ok(h) = SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_proc), Some(hinst.into()), 0) {
            HOOK.with(|c| c.set(h));
        }
    }
}

unsafe fn remove_hook() {
    unsafe {
        let h = HOOK.with(|c| c.replace(HHOOK(std::ptr::null_mut())));
        if !h.0.is_null() {
            let _ = UnhookWindowsHookEx(h);
        }
    }
}

unsafe extern "system" fn ll_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        let msg = wparam.0 as u32;
        let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
        if code >= 0 && (is_down || is_up) {
            let vk = (*(lparam.0 as *const KBDLLHOOKSTRUCT)).vkCode as u16;
            let target = HWND(HOOK_TARGET.with(|t| t.get()) as _);
            // Bits: 1 = ctrl, 2 = alt, 4 = shift.
            let bit = match vk {
                0x11 | 0xA2 | 0xA3 => 1u8,
                0x12 | 0xA4 | 0xA5 => 2,
                0x10 | 0xA0 | 0xA1 => 4,
                _ => 0,
            };
            if bit != 0 {
                HOOK_MODS.with(|m| m.set(if is_down { m.get() | bit } else { m.get() & !bit }));
            } else if is_down {
                let mods = HOOK_MODS.with(|m| m.get());
                let (ctrl, alt, shift) = (mods & 1 != 0, mods & 2 != 0, mods & 4 != 0);
                let nav = matches!(vk, 0x09 | 0x0D | 0x1B) && !ctrl && !alt && !shift;
                if !nav && vk != 0x5B && vk != 0x5C && GetFocus() == target {
                    show_hotkey(target, &hotkey::format(ctrl, alt, shift, false, vk));
                    return LRESULT(1);
                }
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }
}

fn pretty(spec: &str) -> String {
    spec.split('+')
        .map(|p| {
            let p = p.trim();
            let mut c = p.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" + ")
}

fn show_hotkey(h: HWND, spec: &str) {
    HOTKEY_SPEC.with(|s| *s.borrow_mut() = spec.to_string());
    let t = wide(&if spec.is_empty() { "Click here, then press keys".to_string() } else { pretty(spec) });
    unsafe {
        let _ = SetWindowTextW(h, PCWSTR(t.as_ptr()));
    }
}

/// Captures the next key combination while focused (the stock hotkey control rejects many combos).
unsafe extern "system" fn hotkey_proc(h: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM, _id: usize, _data: usize) -> LRESULT {
    unsafe {
        let down = |vk: u16| GetKeyState(vk as i32) < 0;
        let (ctrl, alt, shift) = (down(0x11), down(0x12), down(0x10));
        match msg {
            WM_SETFOCUS => {
                install_hook(h);
                return DefSubclassProc(h, msg, wparam, lparam);
            }
            WM_KILLFOCUS | WM_NCDESTROY => {
                remove_hook();
                return DefSubclassProc(h, msg, wparam, lparam);
            }
            _ => {}
        }
        match msg {
            WM_GETDLGCODE => {
                // Plain Tab/Enter/Esc keep their normal dialog behaviour.
                if lparam.0 != 0 {
                    let m = &*(lparam.0 as *const MSG);
                    if matches!(m.wParam.0 as u16, 0x09 | 0x0D | 0x1B) && !ctrl && !alt && !shift {
                        return LRESULT(0);
                    }
                }
                LRESULT(DLGC_WANTALLKEYS)
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                let vk = wparam.0 as u16;
                let modifier = matches!(vk, 0x10 | 0x11 | 0x12 | 0x5B | 0x5C | 0xA0..=0xA5);
                if !modifier {
                    show_hotkey(h, &hotkey::format(ctrl, alt, shift, false, vk));
                }
                LRESULT(0)
            }
            WM_CHAR | WM_SYSCHAR | WM_KEYUP | WM_SYSKEYUP => LRESULT(0),
            WM_LBUTTONDOWN => {
                let _ = SetFocus(Some(h));
                LRESULT(0)
            }
            _ => DefSubclassProc(h, msg, wparam, lparam),
        }
    }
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
        let _ = ();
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
        let (cw, ch) = (480, 936);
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
        let hk = b.add(w!("EDIT"), "", WS_TABSTOP.0 | ES_READONLY as u32 | ES_CENTER as u32, WS_EX_CLIENTEDGE.0, cx, 28, 200, 23, 0);
        let _ = SetWindowSubclass(hk, Some(hotkey_proc), 1, 0);
        show_hotkey(hk, &cfg.hotkey);
        b.label("Clip length (seconds)", lx, 58, 170);
        let secs = b.edit(&cfg.clip_seconds.to_string(), cx, 58, 70, true);
        b.label("Save clips to", lx, 88, 170);
        let folder = b.edit(&cfg.output_dir.to_string_lossy(), cx, 88, 170, false);
        b.add(w!("BUTTON"), "Browse...", WS_TABSTOP.0 | BS_PUSHBUTTON as u32, 0, 378, 87, 82, 25, ID_BROWSE);
        b.label("Max folder size (GB)", lx, 118, 170);
        let max_gb = b.edit(&cfg.max_folder_gb.to_string(), cx, 118, 70, true);
        b.label("0 = never delete old clips", 280, 118, 180);

        b.group("What to record", 162, 158);
        b.label("Apps to record", lx, 184, 170);
        let apps = b.edit(&cfg.target.processes.join(", "), cx, 184, 260, false);
        b.label("Program names separated by commas, e.g. Dolphin.exe, game.exe", lx, 210, 440);
        let fg = b.check("Also record any fullscreen / borderless app that is in front", cfg.target.fallback_foreground, lx, 236, 440);
        let desktop = b.check("Record the whole desktop when nothing else matches", cfg.target.desktop_fallback, lx, 260, 440);
                b.label("Desktop monitor", lx, 292, 170);
                let mut values = vec!["primary".to_string(), "foreground".to_string()];
                let mut names = vec!["Primary monitor".to_string(), "Monitor of the app in front".to_string()];
                for (dev, label, primary) in app::monitors() {
                    names.push(if primary { format!("{label} - primary") } else { label });
                    values.push(dev);
                }
                let msel = match values.iter().position(|v| v.eq_ignore_ascii_case(&cfg.target.monitor)) {
                    Some(i) => i,
                    None => {
                        names.push(format!("{} (not connected)", cfg.target.monitor));
                        values.push(cfg.target.monitor.clone());
                        values.len() - 1
                    }
                };
                let monitor = b.combo(&names, msel, cx, 292, 260);
                MONITOR_VALUES.with(|m| *m.borrow_mut() = values);

                b.group("Capture method", 326, 184);
                b.label("Method", lx, 348, 170);
                let bsel = BACKENDS.iter().position(|(v, _, _)| v.eq_ignore_ascii_case(&cfg.capture_backend)).unwrap_or(0);
                let rec = crate::config::recommended_backend();
        let backend = b.combo(
            &BACKENDS.map(|(v, n, _)| if v == rec { format!("{n} (recommended)") } else { n.to_string() }),
            bsel,
            cx,
            348,
            264,
        );
                let backend_desc = b.add(w!("STATIC"), BACKENDS[bsel].2, 0, 0, lx, 378, 440, 124, 0);

                b.group("Video", 516, 184);
                b.label("Frame rate", lx, 538, 170);
                let fps = b.combo(&FPS.map(|f| format!("{f} fps")), nearest(&FPS, cfg.fps as i64), cx, 538, 140);
                b.label("Quality (video Mbps)", lx, 568, 170);
                let mbps = b.edit(&(cfg.bitrate_kbps / 1000).max(1).to_string(), cx, 568, 70, true);
                b.label("higher = sharper, bigger files", 280, 568, 180);
                b.label("Max resolution", lx, 598, 170);
        let hsel = HEIGHTS.iter().position(|(h, _)| *h == cfg.max_height).unwrap_or(0);
                let height = b.combo(&HEIGHTS.map(|(_, n)| n.to_string()), hsel, cx, 598, 200);
                b.label("Video codec", lx, 628, 170);
        let csel = CODECS.iter().position(|(c, _)| c.eq_ignore_ascii_case(&cfg.codec)).unwrap_or(0);
                let codec = b.combo(&CODECS.map(|(_, n)| n.to_string()), csel, cx, 628, 200);
                let cursor = b.check("Show the mouse cursor in clips", cfg.capture_cursor, lx, 660, 440);

                b.group("Audio", 710, 120);
                let sys = b.check("Game / system audio", cfg.audio.system, lx, 732, 170);
                b.label("Volume %", 330, 730, 70);
                let sys_vol = b.edit(&((cfg.audio.system_gain * 100.0).round() as u32).to_string(), 405, 730, 55, true);
                let mic = b.check("Microphone", cfg.audio.microphone, lx, 762, 170);
                b.label("Volume %", 330, 760, 70);
                let mic_vol = b.edit(&((cfg.audio.microphone_gain * 100.0).round() as u32).to_string(), 405, 760, 55, true);
                b.label("Audio quality (kbps)", lx, 792, 170);
                let abr = b.combo(&ABR.map(|a| a.to_string()), nearest(&ABR, cfg.audio.bitrate_kbps as i64), cx, 792, 100);

                let autostart = b.check("Start ClipBuffer when I sign in to Windows", autostart_enabled(), lx, 840, 440);
                let notify = b.check("Show a notification when a clip is saved", cfg.notify_on_save, lx, 864, 440);

                b.add(w!("BUTTON"), "Save", WS_TABSTOP.0 | BS_DEFPUSHBUTTON as u32, 0, 292, 896, 85, 28, IDOK);
                b.add(w!("BUTTON"), "Cancel", WS_TABSTOP.0 | BS_PUSHBUTTON as u32, 0, 385, 896, 85, 28, IDCANCEL);

        UI.with(|u| {
                    *u.borrow_mut() = Some(Ui { win, hotkey: hk, secs, folder, max_gb, apps, fg, desktop, monitor, cursor, notify, backend, backend_desc, fps, mbps, height, codec, sys, sys_vol, mic, mic_vol, abr, autostart });
        });
        let _ = ShowWindow(win, SW_SHOW);
        let _ = SetForegroundWindow(win);
        Ok(())
    }
}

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
        let spec = HOTKEY_SPEC.with(|s| s.borrow().clone());
        if spec.is_empty() {
            bail!("Click the hotkey box and press the key combination you want.");
        }
        hotkey::parse(&spec)?;
        cfg.hotkey = spec;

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
        if let Some(m) = MONITOR_VALUES.with(|v| v.borrow().get(selected(ui.monitor)).cloned()) {
            cfg.target.monitor = m;
        }
        cfg.capture_backend = BACKENDS[selected(ui.backend).min(BACKENDS.len() - 1)].0.to_string();
        cfg.capture_cursor = checked(ui.cursor);
        cfg.notify_on_save = checked(ui.notify);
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

// The app's main thread is COM-multithreaded, where the shell folder dialog can hang, so it runs on its own STA thread.
unsafe fn browse(ui: &Ui) {
    let owner = ui.win.0 as isize;
    let _ = std::thread::Builder::new().name("folder-picker".into()).spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let pick = || -> windows::core::Result<String> {
            let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            dlg.SetOptions(dlg.GetOptions()? | FOS_PICKFOLDERS)?;
            dlg.SetTitle(w!("Choose where clips are saved"))?;
            dlg.Show(Some(HWND(owner as _)))?;
            let item = dlg.GetResult()?;
            let p = item.GetDisplayName(SIGDN_FILESYSPATH)?;
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as _));
            Ok(s)
        };
        if let Ok(p) = pick() {
            if !p.is_empty() {
                let boxed = Box::into_raw(Box::new(p));
                if PostMessageW(Some(HWND(owner as _)), WM_PICKED, WPARAM(0), LPARAM(boxed as isize)).is_err() {
                    drop(Box::from_raw(boxed));
                }
            }
        }
        CoUninitialize();
    });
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
                        _ if (wparam.0 >> 16) as u32 == CBN_SELCHANGE && HWND(lparam.0 as _) == ui.backend => {
                            let d = wide(BACKENDS[selected(ui.backend).min(BACKENDS.len() - 1)].2);
                            let _ = SetWindowTextW(ui.backend_desc, PCWSTR(d.as_ptr()));
                        }
                        _ => {}
                    }
                }
                LRESULT(0)
            }
            WM_PICKED => {
                let p = *Box::from_raw(lparam.0 as *mut String);
                if let Some(ui) = UI.with(|u| *u.borrow()) {
                    let w = wide(&p);
                    let _ = SetWindowTextW(ui.folder, PCWSTR(w.as_ptr()));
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

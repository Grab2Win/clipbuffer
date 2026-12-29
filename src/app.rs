use crate::audio::Audio;
use crate::capture::{Session, Source};
use crate::config::{self, Config};
use crate::encoder::{Gpu, SendCom, create_gpu};
use crate::mux;
use crate::ring::Ring;
use anyhow::{Context, Result, bail};
use std::cell::RefCell;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::MediaFoundation::IMFMediaType;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::*;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, PCWSTR, PWSTR, w};

const WM_TRAY: u32 = WM_APP + 1;
const WM_SAVED: u32 = WM_APP + 2;
const TIMER_POLL: usize = 1;
const HOTKEY_ID: i32 = 1;
const ID_SAVE: usize = 1001;
const ID_FOLDER: usize = 1002;
const ID_CONFIG: usize = 1003;
pub const ID_RELOAD: usize = 1004;
const ID_QUIT: usize = 1005;
const ID_SETTINGS: usize = 1006;

pub fn main_window() -> HWND {
    APP.with(|a| a.borrow().as_ref().map(|x| x.hwnd).unwrap_or_default())
}

pub fn current_config() -> Option<Config> {
    APP.with(|a| a.borrow().as_ref().map(|x| x.cfg.clone()))
}

struct App {
    cfg: Config,
    gpu: Gpu,
    ring: Arc<Mutex<Ring>>,
    session: Option<Session>,
    audio: Option<Audio>,
    target: Option<Target>,
    last_type: Option<SendCom<IMFMediaType>>,
    last_audio_type: Option<SendCom<IMFMediaType>>,
    label: String,
    hwnd: HWND,
}

#[derive(Clone)]
struct Target {
    /// HWND for a window, HMONITOR when `monitor` is set.
    hwnd: isize,
    exe: String,
    monitor: bool,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

pub fn log(msg: &str) {
    let path = config::config_path().with_file_name("log.txt");
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > 256 * 1024 {
            let _ = std::fs::remove_file(&path);
        }
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let t = unsafe { GetLocalTime() };
        let _ = writeln!(f, "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {msg}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond);
    }
    #[cfg(debug_assertions)]
    println!("{msg}");
}

/// Fixed output canvas for a monitor, optionally capped in height, so the stream size never
/// changes when a window goes between windowed and fullscreen.
pub fn canvas_for_monitor(mon: HMONITOR, max_height: u32) -> (u32, u32) {
    let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    let (mut w, mut h) = (1920u32, 1080u32);
    if unsafe { GetMonitorInfoW(mon, &mut mi) }.as_bool() {
        w = (mi.rcMonitor.right - mi.rcMonitor.left) as u32;
        h = (mi.rcMonitor.bottom - mi.rcMonitor.top) as u32;
    }
    if max_height > 0 && h > max_height {
        w = (w as u64 * max_height as u64 / h as u64) as u32;
        h = max_height;
    }
    (w & !1, h & !1)
}

pub fn run() -> Result<()> {
    unsafe {
        let mutex = CreateMutexW(None, true, w!("Local\\ClipBufferSingleInstance"))?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(mutex);
            // Launching again (e.g. from a shortcut) opens Settings in the running instance.
            if let Ok(existing) = FindWindowW(w!("ClipBufferWnd"), PCWSTR::null()) {
                let _ = PostMessageW(Some(existing), WM_COMMAND, WPARAM(ID_SETTINGS), LPARAM(0));
            }
            return Ok(());
        }

        let cfg = Config::load()?;
        let gpu = create_gpu().context("creating GPU device")?;
        let ring = Arc::new(Mutex::new(Ring::new(2, cfg.clip_seconds + 2)));

        let hinst = GetModuleHandleW(None)?;
        let class = w!("ClipBufferWnd");
        let wc = WNDCLASSW { lpfnWndProc: Some(wnd_proc), hInstance: hinst.into(), lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(Default::default(), class, w!("ClipBuffer"), WS_OVERLAPPED, 0, 0, 0, 0, None, None, Some(hinst.into()), None)?;

        APP.with(|a| {
            *a.borrow_mut() = Some(App { cfg, gpu, ring, session: None, audio: None, target: None, last_type: None, last_audio_type: None, label: "clip".into(), hwnd });
        });
        add_tray(hwnd);
        APP.with(|a| {
            let app = a.borrow();
            let app = app.as_ref().unwrap();
            if let Err(e) = register_hotkey(hwnd, &app.cfg.hotkey) {
                log(&format!("hotkey registration failed: {e:#}"));
                notify(hwnd, "ClipBuffer", &format!("Hotkey '{}' unavailable; use the tray menu.", app.cfg.hotkey));
            }
        });
        SetTimer(Some(hwnd), TIMER_POLL, 1000, None);
        log("started");

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if crate::settings::is_dialog_message(&msg) {
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        APP.with(|a| a.borrow_mut().take());
        Ok(())
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
        match msg {
            WM_TIMER if wparam.0 == TIMER_POLL => {
                APP.with(|a| {
                    if let Some(app) = a.borrow_mut().as_mut() {
                        poll(app);
                    }
                });
                LRESULT(0)
            }
            WM_HOTKEY => {
                save_clip(hwnd);
                LRESULT(0)
            }
            WM_TRAY => {
                match (lparam.0 & 0xffff) as u32 {
                    WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
                    WM_LBUTTONDBLCLK => save_clip(hwnd),
                    _ => {}
                }
                LRESULT(0)
            }
            WM_COMMAND => {
                match wparam.0 & 0xffff {
                    ID_SAVE => save_clip(hwnd),
                    ID_FOLDER => open_path(&APP.with(|a| a.borrow().as_ref().map(|x| x.cfg.output_dir.clone()).unwrap_or_default())),
                    ID_CONFIG => open_path(&config::config_path()),
                    ID_SETTINGS => crate::settings::open(hwnd),
                    ID_RELOAD => reload(hwnd),
                    ID_QUIT => {
                        let _ = DestroyWindow(hwnd);
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_SAVED => {
                let r = *Box::from_raw(lparam.0 as *mut std::result::Result<String, String>);
                match r {
                    Ok(p) => {
                        log(&format!("saved {p}"));
                        let name = std::path::Path::new(&p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        if current_config().is_none_or(|c| c.notify_on_save) {
                            notify(hwnd, "Clip saved", &name);
                        }
                    }
                    Err(e) => {
                        log(&format!("save failed: {e}"));
                        notify(hwnd, "Clip failed", &e);
                    }
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID);
                remove_tray(hwnd);
                PostQuitMessage(0);
                LRESULT(0)
            }
            m if m == taskbar_created => {
                add_tray(hwnd);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

fn reload(hwnd: HWND) {
    match Config::load() {
        Ok(cfg) => {
            let _ = unsafe { UnregisterHotKey(Some(hwnd), HOTKEY_ID) };
            if let Err(e) = register_hotkey(hwnd, &cfg.hotkey) {
                log(&format!("hotkey registration failed: {e:#}"));
                notify(hwnd, "ClipBuffer", &format!("Hotkey '{}' is unavailable (in use by another app?). Pick another in Settings.", cfg.hotkey));
                return reload_apply(cfg);
            }
            reload_apply(cfg);
            notify(hwnd, "ClipBuffer", "Settings applied");
        }
        Err(e) => notify(hwnd, "Config error", &format!("{e:#}")),
    }
}

fn reload_apply(cfg: Config) {
    APP.with(|a| {
        if let Some(app) = a.borrow_mut().as_mut() {
            app.ring.lock().unwrap().set_seconds(cfg.clip_seconds + 2);
            // Encoder settings only apply to new sessions.
            app.session = None;
            app.audio = None;
            app.target = None;
            app.ring.lock().unwrap().clear();
            app.cfg = cfg;
        }
    });
}

fn poll(app: &mut App) {
    // Plugging in a display or a driver reset can remove the GPU device for good; every later capture
    // attempt then fails until the device is rebuilt.
    if unsafe { app.gpu.device.GetDeviceRemovedReason() }.is_err() {
        match create_gpu() {
            Ok(g) => {
                app.session = None;
                app.audio = None;
                app.target = None;
                app.gpu = g;
                log("GPU device was lost; recreated");
            }
            Err(e) => {
                log(&format!("GPU device lost and could not be recreated: {e:#}"));
                return;
            }
        }
    }
    if let Some(s) = &app.session {
        let gone = s.closed.load(std::sync::atomic::Ordering::SeqCst)
            || app.target.as_ref().is_some_and(|t| !t.monitor && !unsafe { IsWindow(Some(HWND(t.hwnd as _))) }.as_bool());
        if gone {
            // Keep the buffered footage so the last seconds of a closed game can still be clipped.
            app.last_type = s.video_type();
            app.last_audio_type = app.audio.as_ref().and_then(|a| a.media_type());
            app.session = None;
            app.audio = None;
            log("target closed; capture stopped (buffer kept)");
        }
    }
    let wanted = find_target(&app.cfg, app.hwnd);
    let Some(w) = wanted else { return };
    if w.monitor && app.session.is_some() {
        // Desktop is only a last resort; never replace a live window session with it.
        return;
    }
    if app.session.is_some() && app.target.as_ref().is_some_and(|t| t.hwnd == w.hwnd && t.monitor == w.monitor) {
        return;
    }
    let mon = if w.monitor { HMONITOR(w.hwnd as _) } else { unsafe { MonitorFromWindow(HWND(w.hwnd as _), MONITOR_DEFAULTTOPRIMARY) } };
    let canvas = canvas_for_monitor(mon, app.cfg.max_height);
    app.session = None;
    app.audio = None;
    app.ring.lock().unwrap().clear();
    let source = if w.monitor { Source::Monitor(w.hwnd) } else { Source::Window(w.hwnd) };
    match Session::start(&app.gpu, source, canvas, &app.cfg, app.ring.clone()) {
        Ok(s) => {
            log(&format!("capturing {} ({}x{}) with {} via {}", w.exe, s.size.0, s.size.1, s.encoder.encoder_name, s.backend_name));
            app.label = w.exe.trim_end_matches(".exe").trim_end_matches(".EXE").to_string();
            app.session = Some(s);
            app.target = Some(w);
            if app.cfg.audio.system || app.cfg.audio.microphone {
                match Audio::start(&app.cfg.audio, app.ring.clone()) {
                    Ok(a) => app.audio = Some(a),
                    Err(e) => log(&format!("audio unavailable: {e:#}")),
                }
            }
        }
        Err(e) => {
            log(&format!("could not capture {}: {e:#}", w.exe));
            app.target = None;
        }
    }
}

fn exe_name(hwnd: HWND) -> Option<String> {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 520];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(h);
        if !ok {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        full.rsplit('\\').next().map(str::to_owned)
    }
}

struct Cand {
    hwnd: HWND,
    exe: String,
    area: i64,
}

unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    unsafe {
        let v = &mut *(lparam.0 as *mut Vec<Cand>);
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return true.into();
        }
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut _ as *mut c_void, 4);
        if cloaked != 0 || GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0 {
            return true.into();
        }
        let mut r = RECT::default();
        if GetClientRect(hwnd, &mut r).is_err() {
            return true.into();
        }
        let area = (r.right - r.left) as i64 * (r.bottom - r.top) as i64;
        if area < 160 * 120 {
            return true.into();
        }
        if let Some(exe) = exe_name(hwnd) {
            v.push(Cand { hwnd, exe, area });
        }
        true.into()
    }
}

fn find_target(cfg: &Config, own: HWND) -> Option<Target> {
    let mut cands: Vec<Cand> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut cands as *mut _ as isize));
    }
    for name in &cfg.target.processes {
        if let Some(c) = cands.iter().filter(|c| c.exe.eq_ignore_ascii_case(name)).max_by_key(|c| c.area) {
            return Some(Target { hwnd: c.hwnd.0 as isize, exe: c.exe.clone(), monitor: false });
        }
    }
    if cfg.target.fallback_foreground {
        if let Some(t) = foreground_fullscreen(&cands, own) {
            return Some(t);
        }
    }
    if cfg.target.desktop_fallback {
        let mon = pick_monitor(&cfg.target.monitor);
        return Some(Target { hwnd: mon.0 as isize, exe: "desktop".into(), monitor: true });
    }
    None
}

fn primary_monitor() -> HMONITOR {
    unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) }
}

/// Connected monitors as (device name like `\\.\DISPLAY2`, "Display 2 (2560x1440)" label, is primary).
pub fn monitors() -> Vec<(String, String, bool)> {
    unsafe extern "system" fn cb(mon: HMONITOR, _: HDC, _: *mut RECT, lparam: LPARAM) -> BOOL {
        unsafe {
            let v = &mut *(lparam.0 as *mut Vec<(String, String, bool)>);
            let mut mi = MONITORINFOEXW::default();
            mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
            if GetMonitorInfoW(mon, &mut mi as *mut _ as *mut MONITORINFO).as_bool() {
                let len = mi.szDevice.iter().position(|&c| c == 0).unwrap_or(mi.szDevice.len());
                let dev = String::from_utf16_lossy(&mi.szDevice[..len]);
                let r = mi.monitorInfo.rcMonitor;
                let num = dev.trim_start_matches(r"\\.\DISPLAY");
                let label = format!("Display {num} ({}x{})", r.right - r.left, r.bottom - r.top);
                v.push((dev, label, mi.monitorInfo.dwFlags & 1 != 0));
            }
            true.into()
        }
    }
    let mut v = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(cb), LPARAM(&mut v as *mut _ as isize));
    }
    v.sort();
    v
}

fn pick_monitor(setting: &str) -> HMONITOR {
    if setting.eq_ignore_ascii_case("foreground") {
        let fg = unsafe { GetForegroundWindow() };
        if !fg.0.is_null() {
            return unsafe { MonitorFromWindow(fg, MONITOR_DEFAULTTOPRIMARY) };
        }
    } else if !setting.eq_ignore_ascii_case("primary") {
        struct Find(String, HMONITOR);
        unsafe extern "system" fn cb(mon: HMONITOR, _: HDC, _: *mut RECT, lparam: LPARAM) -> BOOL {
            unsafe {
                let f = &mut *(lparam.0 as *mut Find);
                let mut mi = MONITORINFOEXW::default();
                mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
                if GetMonitorInfoW(mon, &mut mi as *mut _ as *mut MONITORINFO).as_bool() {
                    let len = mi.szDevice.iter().position(|&c| c == 0).unwrap_or(mi.szDevice.len());
                    if String::from_utf16_lossy(&mi.szDevice[..len]).eq_ignore_ascii_case(&f.0) {
                        f.1 = mon;
                    }
                }
                true.into()
            }
        }
        let mut f = Find(setting.to_string(), HMONITOR::default());
        unsafe {
            let _ = EnumDisplayMonitors(None, None, Some(cb), LPARAM(&mut f as *mut _ as isize));
        }
        if !f.1.0.is_null() {
            return f.1;
        }
    }
    primary_monitor()
}

fn foreground_fullscreen(cands: &[Cand], own: HWND) -> Option<Target> {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() || fg == own {
            return None;
        }
        let c = cands.iter().find(|c| c.hwnd == fg)?;
        let mut class = [0u16; 64];
        let n = GetClassNameW(fg, &mut class) as usize;
        let class = String::from_utf16_lossy(&class[..n]);
        if ["Progman", "WorkerW", "Shell_TrayWnd"].contains(&class.as_str()) || c.exe.eq_ignore_ascii_case("explorer.exe") {
            return None;
        }
        // Only fullscreen / borderless windows count as "a game or video" for the fallback.
        let mon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let mut wr = RECT::default();
        if !GetMonitorInfoW(mon, &mut mi).as_bool() || GetWindowRect(fg, &mut wr).is_err() {
            return None;
        }
        let m = mi.rcMonitor;
        if wr.left <= m.left && wr.top <= m.top && wr.right >= m.right && wr.bottom >= m.bottom {
            Some(Target { hwnd: fg.0 as isize, exe: c.exe.clone(), monitor: false })
        } else {
            None
        }
    }
}

fn timestamp() -> String {
    let t = unsafe { GetLocalTime() };
    format!("{:04}-{:02}-{:02}_{:02}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

fn save_clip(hwnd: HWND) {
    let job = APP.with(|a| {
        let a = a.borrow();
        let app = a.as_ref()?;
        let vt = app.session.as_ref().and_then(|s| s.video_type()).or_else(|| app.last_type.as_ref().map(|t| SendCom(t.0.clone())))?;
        let at = app.audio.as_ref().and_then(|a| a.media_type()).or_else(|| app.last_audio_type.as_ref().map(|t| SendCom(t.0.clone())));
        let mut snap = app.ring.lock().unwrap().snapshot(app.cfg.clip_seconds)?;
        if at.is_none() || snap.tracks.get(1).is_none_or(|t| t.is_empty()) {
            snap.tracks.truncate(1);
        }
        let at = if snap.tracks.len() > 1 { at } else { None };
        let dir = app.cfg.output_dir.clone();
        let name = format!("{}_{}.mp4", app.label, timestamp());
        Some((vt, at, snap, dir, name, app.cfg.max_folder_gb))
    });
    let Some((vt, at, snap, dir, name, max_gb)) = job else {
        notify(hwnd, "ClipBuffer", "Nothing to save yet");
        return;
    };
    let hwnd_raw = SendCom(hwnd.0 as isize);
    let vt = SendCom((vt, at));
    let _ = std::thread::Builder::new().name("save".into()).spawn(move || {
        let (vt, hwnd_raw) = (vt, hwnd_raw);
        let result = (|| -> Result<String> {
            std::fs::create_dir_all(&dir)?;
            let path = dir.join(&name);
            let audio: Vec<IMFMediaType> = vt.0.1.iter().map(|t| t.0.clone()).collect();
            mux::write_clip(&path, &vt.0.0.0, &audio, &snap)?;
            if max_gb > 0 {
                trim_folder(&dir, max_gb as u64 * 1_000_000_000);
            }
            Ok(path.display().to_string())
        })();
        let boxed = Box::new(result.map_err(|e| format!("{e:#}")));
        unsafe {
            let _ = PostMessageW(Some(HWND(hwnd_raw.0 as _)), WM_SAVED, WPARAM(0), LPARAM(Box::into_raw(boxed) as isize));
        }
    });
}

fn trim_folder(dir: &PathBuf, limit: u64) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<_> = rd
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("mp4")))
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            Some((m.modified().ok()?, m.len(), e.path()))
        })
        .collect();
    files.sort();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    for (_, len, path) in files {
        if total <= limit {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            total -= len;
        }
    }
}

fn open_path(p: &std::path::Path) {
    let wide: Vec<u16> = p.as_os_str().to_string_lossy().encode_utf16().chain(Some(0)).collect();
    if p.is_dir() || p.exists() {
        unsafe { ShellExecuteW(None, w!("open"), PCWSTR(wide.as_ptr()), None, None, SW_SHOWNORMAL) };
    } else if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(p);
        let _ = parent;
        unsafe { ShellExecuteW(None, w!("open"), PCWSTR(wide.as_ptr()), None, None, SW_SHOWNORMAL) };
    }
}

fn register_hotkey(hwnd: HWND, spec: &str) -> Result<()> {
    let (mods, key) = crate::hotkey::parse(spec)?;
    unsafe { RegisterHotKey(Some(hwnd), HOTKEY_ID, mods, key as u32) }.context("RegisterHotKey (already in use?)")
}

fn tray_data(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: 1, ..Default::default() };
    nid.uCallbackMessage = WM_TRAY;
    nid
}

fn copy_wide(dst: &mut [u16], s: &str) {
    let n = s.encode_utf16().take(dst.len() - 1).enumerate().map(|(i, c)| dst[i] = c).count();
    dst[n] = 0;
}

/// The icon embedded in the exe (resource id 1), falling back to the stock icon.
pub fn app_icon() -> HICON {
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        LoadIconW(Some(hinst.into()), PCWSTR(1 as *const u16)).or_else(|_| LoadIconW(None, IDI_APPLICATION)).unwrap_or_default()
    }
}

fn add_tray(hwnd: HWND) {
    unsafe {
        let mut nid = tray_data(hwnd);
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        nid.hIcon = app_icon();
        copy_wide(&mut nid.szTip, "ClipBuffer - double-click to save a clip");
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
    }
}

fn remove_tray(hwnd: HWND) {
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &tray_data(hwnd));
    }
}

fn notify(hwnd: HWND, title: &str, text: &str) {
    unsafe {
        let mut nid = tray_data(hwnd);
        nid.uFlags = NIF_INFO;
        copy_wide(&mut nid.szInfoTitle, title);
        copy_wide(&mut nid.szInfo, text);
        nid.dwInfoFlags = NIIF_INFO | NIIF_NOSOUND;
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

fn show_menu(hwnd: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, ID_SETTINGS, w!("Settings..."));
        let _ = AppendMenuW(menu, MF_STRING, ID_SAVE, w!("Save clip now"));
        let _ = AppendMenuW(menu, MF_STRING, ID_FOLDER, w!("Open clips folder"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, ID_CONFIG, w!("Open settings file"));
        let _ = AppendMenuW(menu, MF_STRING, ID_RELOAD, w!("Reload settings"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, ID_QUIT, w!("Quit"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON, pt.x, pt.y, Some(0), hwnd, None);
        let _ = DestroyMenu(menu);
    }
}

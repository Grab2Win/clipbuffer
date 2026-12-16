//! Desktop Duplication capture backend. Records the monitor a target is on (cropped to the window when
//! the target is a window), which on Windows 10 avoids the yellow capture border of Windows.Graphics.Capture.

use crate::capture::{SharedState, Source, qpc_100ns};
use crate::cursor::CursorRenderer;
use crate::encoder::{Gpu, SendCom};
use anyhow::{Context, Result, anyhow};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{ClientToScreen, HMONITOR, MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::System::Performance::QueryPerformanceFrequency;
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, IsIconic, IsWindow};
use windows::core::Interface;

struct Dup {
    dup: IDXGIOutputDuplication,
    monitor: HMONITOR,
    desk: RECT,
}

unsafe fn open(dev: &ID3D11Device, monitor: HMONITOR) -> Result<Dup> {
    unsafe {
        let adapter = dev.cast::<IDXGIDevice>()?.GetAdapter()?;
        let mut i = 0;
        while let Ok(out) = adapter.EnumOutputs(i) {
            i += 1;
            let desc = out.GetDesc()?;
            if desc.Monitor == monitor {
                let dup = out.cast::<IDXGIOutput1>()?.DuplicateOutput(dev).context("DuplicateOutput")?;
                return Ok(Dup { dup, monitor, desk: desc.DesktopCoordinates });
            }
        }
        Err(anyhow!("monitor is not on the rendering GPU"))
    }
}

fn target_monitor(source: Source) -> HMONITOR {
    match source {
        Source::Monitor(h) => HMONITOR(h as _),
        Source::Window(h) => unsafe { MonitorFromWindow(HWND(h as _), MONITOR_DEFAULTTONEAREST) },
    }
}

/// Region of the duplicated monitor to record, in desktop coordinates. None if there's nothing to show.
fn crop(source: Source, desk: RECT) -> Option<RECT> {
    let r = match source {
        Source::Monitor(_) => desk,
        Source::Window(h) => unsafe {
            let hwnd = HWND(h as _);
            if IsIconic(hwnd).as_bool() {
                return None;
            }
            let mut c = RECT::default();
            GetClientRect(hwnd, &mut c).ok()?;
            let mut o = POINT::default();
            if !ClientToScreen(hwnd, &mut o).as_bool() {
                return None;
            }
            RECT { left: o.x, top: o.y, right: o.x + c.right, bottom: o.y + c.bottom }
        },
    };
    let r = RECT { left: r.left.max(desk.left), top: r.top.max(desk.top), right: r.right.min(desk.right), bottom: r.bottom.min(desk.bottom) };
    (r.right - r.left >= 2 && r.bottom - r.top >= 2).then_some(r)
}

struct Work {
    tex: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
    w: u32,
    h: u32,
}

unsafe fn make_work(dev: &ID3D11Device, w: u32, h: u32) -> Result<Work> {
    unsafe {
        let td = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            ..Default::default()
        };
        let mut tex = None;
        dev.CreateTexture2D(&td, None, Some(&mut tex))?;
        let tex = tex.context("work texture")?;
        let mut rtv = None;
        dev.CreateRenderTargetView(&tex, None, Some(&mut rtv))?;
        Ok(Work { tex, rtv: rtv.context("work view")?, w, h })
    }
}

/// Starts the capture thread. Fails (so the caller can fall back) if duplication can't be set up.
pub(crate) fn start(
    gpu: &Gpu,
    source: Source,
    cursor: bool,
    state: &SharedState,
    frames: &Arc<AtomicU64>,
    stop: &Arc<AtomicBool>,
    closed: &Arc<AtomicBool>,
) -> Result<std::thread::JoinHandle<()>> {
    let (dev, ctx) = (SendCom(gpu.device.clone()), SendCom(gpu.context.clone()));
    let (state, frames, closed) = (state.clone(), frames.clone(), closed.clone());
    let thread_stop = stop.clone();
    let (tx, rx) = mpsc::channel::<std::result::Result<(), String>>();
    let join = std::thread::Builder::new().name("duplication".into()).spawn(move || unsafe {
        run(dev.get(), ctx.get(), source, cursor, &state, &frames, &thread_stop, &closed, tx);
    })?;
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => Ok(join),
        Ok(Err(e)) => {
            let _ = join.join();
            Err(anyhow!(e))
        }
        Err(_) => {
            stop.store(true, Ordering::SeqCst);
            let _ = join.join();
            Err(anyhow!("timed out starting duplication"))
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn run(
    dev: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
    source: Source,
    cursor_on: bool,
    state: &SharedState,
    frames: &AtomicU64,
    stop: &AtomicBool,
    closed: &AtomicBool,
    ready: mpsc::Sender<std::result::Result<(), String>>,
) {
    unsafe {
        let mut dup = match open(dev, target_monitor(source)) {
            Ok(d) => d,
            Err(e) => {
                let _ = ready.send(Err(format!("{e:#}")));
                return;
            }
        };
        let mut cursor = if cursor_on {
            match CursorRenderer::new(dev) {
                Ok(c) => Some(c),
                Err(e) => {
                    crate::app::log(&format!("cursor overlay unavailable: {e:#}"));
                    None
                }
            }
        } else {
            None
        };
        let _ = ready.send(Ok(()));

        let mut freq = 0i64;
        let _ = QueryPerformanceFrequency(&mut freq);
        // `base` holds the latest desktop image; `out` is base plus the cursor. Output frames are emitted on a
        // fixed timer from these, not when the display happens to present, so spacing stays perfectly even.
        let mut base: Option<Work> = None;
        let mut out: Option<Work> = None;
        let dur = state.lock().unwrap().0.frame_dur();
        let mut tick = 0i64;
        let mut shape_buf: Vec<u8> = Vec::new();
        let mut last_try = std::time::Instant::now() - Duration::from_secs(1);
        let mut last_present = std::time::Instant::now();
        let mut reopens = 0u32;
        let mut last_logged = std::time::Instant::now() - Duration::from_secs(60);

        while !stop.load(Ordering::SeqCst) {
            // A duplication can silently stop delivering updates (no error, just timeouts) while the screen
            // keeps changing. Re-opening is cheap and hands back the current image, so do it whenever nothing
            // has been presented for a while; on a truly static screen it's harmless.
            if last_present.elapsed() >= Duration::from_secs(5) {
                last_present = std::time::Instant::now();
                if let Ok(d) = open(dev, target_monitor(source)) {
                    dup = d;
                    reopens += 1;
                    if last_logged.elapsed() >= Duration::from_secs(60) {
                        last_logged = std::time::Instant::now();
                        crate::app::log(&format!("duplication idle, re-opened ({reopens} total)"));
                    }
                }
            }

            if let Source::Window(h) = source {
                let hwnd = HWND(h as _);
                if !IsWindow(Some(hwnd)).as_bool() {
                    closed.store(true, Ordering::SeqCst);
                    return;
                }
                let m = target_monitor(source);
                if m != dup.monitor {
                    // The window moved to another monitor.
                    if let Ok(d) = open(dev, m) {
                        dup = d;
                    }
                }
            }

            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res: Option<IDXGIResource> = None;
            let wait_ms = if base.is_some() && tick != 0 { ((tick - qpc_100ns()) / 10_000).clamp(1, 100) as u32 } else { 100 };
            let acquired = match dup.dup.AcquireNextFrame(wait_ms, &mut info, &mut res) {
                Ok(()) => true,
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => false,
                Err(_) => {
                    // Access is lost on display mode changes, the lock screen, UAC and the like: reconnect.
                    while !stop.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(250));
                        if let Ok(d) = open(dev, target_monitor(source)) {
                            dup = d;
                            break;
                        }
                    }
                    continue;
                }
            };

            if acquired {
            if let Some(c) = cursor.as_mut() {
                if info.LastMouseUpdateTime != 0 {
                    c.set_position(info.PointerPosition.Position, info.PointerPosition.Visible.as_bool());
                }
                if info.PointerShapeBufferSize > 0 {
                    shape_buf.resize(info.PointerShapeBufferSize as usize, 0);
                    let mut needed = 0u32;
                    let mut sinfo = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
                    if dup.dup.GetFramePointerShape(shape_buf.len() as u32, shape_buf.as_mut_ptr() as _, &mut needed, &mut sinfo).is_ok() {
                        if let Err(e) = c.set_shape(dev, &sinfo, &shape_buf) {
                            crate::app::log(&format!("cursor shape: {e:#}"));
                        }
                    }
                }
            }

            if let Some(c) = cursor.as_mut() {
                if !c.has_shape() && info.PointerPosition.Visible.as_bool() && last_try.elapsed() >= Duration::from_secs(1) {
                    last_try = std::time::Instant::now();
                    if let Err(e) = c.set_shape_from_system(dev) {
                        crate::app::log(&format!("system cursor shape: {e:#}"));
                    }
                }
            }

                if info.LastPresentTime != 0 {
                    last_present = std::time::Instant::now();
                    if let (Some(r), Some(res)) = (crop(source, dup.desk), res.as_ref()) {
                        let (cw, ch) = ((r.right - r.left) as u32, (r.bottom - r.top) as u32);
                        if base.as_ref().is_none_or(|w| w.w != cw || w.h != ch) {
                            base = make_work(dev, cw, ch).ok();
                            out = if cursor.is_some() { make_work(dev, cw, ch).ok() } else { None };
                        }
                        if let (Some(w), Ok(src)) = (base.as_ref(), res.cast::<ID3D11Texture2D>()) {
                            let (ox, oy) = (r.left - dup.desk.left, r.top - dup.desk.top);
                            let bx = D3D11_BOX { left: ox as u32, top: oy as u32, front: 0, right: (ox + cw as i32) as u32, bottom: (oy + ch as i32) as u32, back: 1 };
                            ctx.CopySubresourceRegion(&w.tex, 0, 0, 0, 0, &src, 0, Some(&bx));
                        }
                    }
                }
                let _ = dup.dup.ReleaseFrame();
            }

            if let Some(b) = base.as_ref() {
                let mut now = qpc_100ns();
                if tick == 0 || now - tick > dur * 4 {
                    tick = now;
                }
                let mut n = 0;
                while now >= tick && n < 3 {
                    let pushed = {
                        let mut g = state.lock().unwrap();
                        let st = &mut g.0;
                        match (cursor.as_ref(), out.as_ref(), crop(source, dup.desk)) {
                            (Some(c), Some(o), Some(r)) => {
                                ctx.CopyResource(&o.tex, &b.tex);
                                c.draw(ctx, &o.rtv, o.w, o.h, r.left - dup.desk.left, r.top - dup.desk.top);
                                st.push(&o.tex, o.w, o.h, tick)
                            }
                            _ => st.push(&b.tex, b.w, b.h, tick),
                        }
                    };
                    if pushed {
                        frames.fetch_add(1, Ordering::Relaxed);
                    }
                    tick += dur;
                    n += 1;
                    now = qpc_100ns();
                }
            }
        }
    }
}

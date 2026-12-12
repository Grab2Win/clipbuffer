use crate::config::Config;
use crate::encoder::*;
use crate::ring::Ring;
use anyhow::{Context, Result};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::*;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
use windows::core::{IInspectable, Interface};

#[derive(Clone, Copy, Debug)]
pub enum Source {
    Window(isize),
    Monitor(isize),
}

pub(crate) struct State {
    conv: Converter,
    enc: Arc<Encoder>,
    last_pts: i64,
    /// Output frame interval (100 ns) and the time the next frame is due. Capture delivers one frame
    /// per monitor refresh (e.g. 165 Hz), so frames are picked on a fixed schedule at the target fps.
    frame_dur: i64,
    next_due: i64,
    pool_size: windows::Graphics::SizeInt32,
    last_tex: Option<ID3D11Texture2D>,
}

impl State {
    pub(crate) fn frame_dur(&self) -> i64 {
        self.frame_dur
    }

    /// Whether a frame captured at `pts` is the next one the output schedule wants.
    pub(crate) fn due(&self, pts: i64) -> bool {
        pts >= self.next_due - self.frame_dur / 2
    }

    /// Converts and submits a due frame, stamping it on the even schedule rather than the monitor's
    /// refresh grid (kept within a fraction of an interval of the real capture time) so playback is smooth.
    pub(crate) fn push(&mut self, tex: &ID3D11Texture2D, w: u32, h: u32, pts: i64) -> bool {
        let stamp = self.next_due.clamp(pts - self.frame_dur / 2, pts + self.frame_dur / 2).max(self.last_pts + 1);
        let Ok(nv12) = self.conv.convert(tex, w, h) else { return false };
        self.last_tex = Some(nv12.clone());
        if !self.enc.submit(Frame { tex: SendCom(nv12), pts: stamp }) {
            return false;
        }
        self.last_pts = stamp;
        self.next_due = if pts > self.next_due + self.frame_dur { pts + self.frame_dur } else { self.next_due + self.frame_dur };
        true
    }
}

pub(crate) type SharedState = Arc<Mutex<SendCom<State>>>;

/// Same clock as the capture frames' SystemRelativeTime and WASAPI QPC positions.
pub fn qpc_100ns() -> i64 {
    let (mut c, mut f) = (0i64, 0i64);
    unsafe {
        let _ = QueryPerformanceCounter(&mut c);
        let _ = QueryPerformanceFrequency(&mut f);
    }
    (c as i128 * 10_000_000 / f as i128) as i64
}

fn source_size(source: Source) -> (u32, u32) {
    unsafe {
        let mut r = RECT::default();
        match source {
            Source::Monitor(h) => {
                let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
                if GetMonitorInfoW(HMONITOR(h as _), &mut mi).as_bool() {
                    r = mi.rcMonitor;
                }
            }
            Source::Window(h) => {
                let _ = GetClientRect(HWND(h as _), &mut r);
            }
        }
        (((r.right - r.left).max(2)) as u32, ((r.bottom - r.top).max(2)) as u32)
    }
}

enum Backend {
    Wgc { _item: GraphicsCaptureItem, capture: GraphicsCaptureSession, pool: Direct3D11CaptureFramePool, token: i64 },
    Duplication(Option<std::thread::JoinHandle<()>>),
}

/// One live capture -> convert -> encode -> ring pipeline for a single target.
pub struct Session {
    backend: Backend,
    stop: Arc<AtomicBool>,
    heartbeat: Option<std::thread::JoinHandle<()>>,
    pub closed: Arc<AtomicBool>,
    pub frames: Arc<AtomicU64>,
    pub encoder: Arc<Encoder>,
    pub size: (u32, u32),
    /// Which backend is actually running ("duplication" or "wgc").
    pub backend_name: &'static str,
}

impl Session {
    pub fn start(gpu: &Gpu, source: Source, canvas: (u32, u32), cfg: &Config, ring: Arc<Mutex<Ring>>) -> Result<Self> {
        unsafe {
            let (sw, sh) = source_size(source);
            let (dw, dh) = (canvas.0 & !1, canvas.1 & !1);
            let params = EncoderParams {
                width: dw,
                height: dh,
                fps: cfg.fps,
                bitrate_kbps: cfg.bitrate_kbps,
                codec: Codec::parse(&cfg.codec),
            };
            let encoder = Arc::new(Encoder::start(gpu, &params, ring)?);
            let conv = Converter::new(gpu, sw, sh, dw, dh, cfg.fps)?;
            let state: SharedState = Arc::new(Mutex::new(SendCom(State {
                conv,
                enc: encoder.clone(),
                last_pts: i64::MIN / 2,
                frame_dur: 10_000_000 / cfg.fps as i64,
                next_due: i64::MIN / 2,
                pool_size: windows::Graphics::SizeInt32 { Width: sw as i32, Height: sh as i32 },
                last_tex: None,
            })));
            let frames = Arc::new(AtomicU64::new(0));
            let closed = Arc::new(AtomicBool::new(false));
            let stop = Arc::new(AtomicBool::new(false));

            // Capture only delivers frames when pixels change; repeat the last frame at a low rate
            // while the target is static so the buffer never has holes.
            let (hb_state, hb_stop) = (state.clone(), stop.clone());
            let heartbeat = std::thread::Builder::new().name("heartbeat".into()).spawn(move || {
                while !hb_stop.load(Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    let mut g = hb_state.lock().unwrap();
                    let st = &mut g.0;
                    let now = qpc_100ns();
                    if now - st.last_pts >= 2_000_000 {
                        if let Some(tex) = st.last_tex.clone() {
                            if st.enc.submit(Frame { tex: SendCom(tex), pts: now }) {
                                st.last_pts = now;
                                st.next_due = now + st.frame_dur;
                            }
                        }
                    }
                }
            })?;

            let mut session = Self { backend: Backend::Duplication(None), stop, heartbeat: Some(heartbeat), closed, frames, encoder, size: (dw, dh), backend_name: "duplication" };

            // On failure `session` is dropped, which stops the heartbeat and the encoder.
            if !cfg.capture_backend.eq_ignore_ascii_case("wgc") {
                match crate::duplication::start(gpu, source, cfg.capture_cursor, &state, &session.frames, &session.stop, &session.closed) {
                    Ok(join) => {
                        session.backend = Backend::Duplication(Some(join));
                        return Ok(session);
                    }
                    Err(e) => crate::app::log(&format!("desktop duplication unavailable ({e:#}); using window capture")),
                }
            }
            session.backend = start_wgc(gpu, source, cfg, &state, &session.frames, &session.closed)?;
            session.backend_name = "wgc";
            Ok(session)
        }
    }

    pub fn video_type(&self) -> Option<SendCom<windows::Win32::Media::MediaFoundation::IMFMediaType>> {
        self.encoder.out_type.lock().unwrap().as_ref().map(|t| SendCom(t.0.clone()))
    }
}

unsafe fn start_wgc(gpu: &Gpu, source: Source, cfg: &Config, state: &SharedState, frames: &Arc<AtomicU64>, closed: &Arc<AtomicBool>) -> Result<Backend> {
    unsafe {
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = match source {
            Source::Window(h) => interop.CreateForWindow(HWND(h as _))?,
            Source::Monitor(h) => interop.CreateForMonitor(HMONITOR(h as _))?,
        };
        let size = item.Size()?;
        state.lock().unwrap().0.pool_size = size;

        let dxgi: IDXGIDevice = gpu.device.cast()?;
        let d3d: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?;
        let d3d = SendCom(d3d);
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(d3d.get(), DirectXPixelFormat::B8G8R8A8UIntNormalized, 3, size)?;

        let frames2 = frames.clone();
        let cb_state = state.clone();
        let token = pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |sender, _| {
            let Some(pool) = sender.as_ref() else { return Ok(()) };
            let Ok(frame) = pool.TryGetNextFrame() else { return Ok(()) };
            let pts = frame.SystemRelativeTime()?.duration;
            let content = frame.ContentSize()?;
            let mut st = cb_state.lock().unwrap();
            let st = &mut st.0;

            if content.Width != st.pool_size.Width || content.Height != st.pool_size.Height {
                st.pool_size = content;
                let _ = pool.Recreate(d3d.get(), DirectXPixelFormat::B8G8R8A8UIntNormalized, 3, content);
                return Ok(());
            }
            if !st.due(pts) {
                return Ok(());
            }
            let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
            let tex: ID3D11Texture2D = access.GetInterface()?;
            if st.push(&tex, content.Width.max(2) as u32, content.Height.max(2) as u32, pts) {
                frames2.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        }))?;

        let closed2 = closed.clone();
        item.Closed(&TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
            closed2.store(true, Ordering::SeqCst);
            Ok(())
        }))?;

        let capture = pool.CreateCaptureSession(&item)?;
        let _ = capture.SetIsCursorCaptureEnabled(cfg.capture_cursor);
        let _ = capture.SetIsBorderRequired(false);
        capture.StartCapture().context("StartCapture")?;
        Ok(Backend::Wgc { _item: item, capture, pool, token })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        match &mut self.backend {
            Backend::Wgc { capture, pool, token, .. } => {
                let _ = pool.RemoveFrameArrived(*token);
                let _ = capture.Close();
                let _ = pool.Close();
            }
            Backend::Duplication(join) => {
                if let Some(h) = join.take() {
                    let _ = h.join();
                }
            }
        }
        if let Some(h) = self.heartbeat.take() {
            let _ = h.join();
        }
    }
}

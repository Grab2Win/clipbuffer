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
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{IInspectable, Interface};

#[derive(Clone, Copy, Debug)]
pub enum Source {
    Window(isize),
    Monitor(isize),
}

struct State {
    conv: Converter,
    enc: Arc<Encoder>,
    src: (u32, u32),
    last_pts: i64,
    /// Output frame interval (100 ns) and the time the next frame is due. Capture delivers one frame
    /// per monitor refresh (e.g. 165 Hz), so frames are picked on a fixed schedule at the target fps.
    frame_dur: i64,
    next_due: i64,
    pool_size: windows::Graphics::SizeInt32,
    last_tex: Option<ID3D11Texture2D>,
}

/// Same clock as the capture frames' SystemRelativeTime and WASAPI QPC positions.
pub fn qpc_100ns() -> i64 {
    let (mut c, mut f) = (0i64, 0i64);
    unsafe {
        let _ = QueryPerformanceCounter(&mut c);
        let _ = QueryPerformanceFrequency(&mut f);
    }
    (c as i128 * 10_000_000 / f as i128) as i64
}

/// One live capture -> convert -> encode -> ring pipeline for a single target.
pub struct Session {
    _item: GraphicsCaptureItem,
    capture: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    token: i64,
    stop: Arc<AtomicBool>,
    heartbeat: Option<std::thread::JoinHandle<()>>,
    pub closed: Arc<AtomicBool>,
    pub frames: Arc<AtomicU64>,
    pub encoder: Arc<Encoder>,
    pub size: (u32, u32),
}

impl Session {
    pub fn start(gpu: &Gpu, source: Source, canvas: (u32, u32), cfg: &Config, ring: Arc<Mutex<Ring>>) -> Result<Self> {
        unsafe {
            let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            let item: GraphicsCaptureItem = match source {
                Source::Window(h) => interop.CreateForWindow(HWND(h as _))?,
                Source::Monitor(h) => interop.CreateForMonitor(HMONITOR(h as _))?,
            };
            let size = item.Size()?;
            let (sw, sh) = (size.Width.max(2) as u32, size.Height.max(2) as u32);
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

            let dxgi: IDXGIDevice = gpu.device.cast()?;
            let d3d: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?;
            let d3d = SendCom(d3d);
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(d3d.get(), DirectXPixelFormat::B8G8R8A8UIntNormalized, 3, size)?;

            let state = Arc::new(Mutex::new(SendCom(State {
                conv,
                enc: encoder.clone(),
                src: (sw, sh),
                last_pts: i64::MIN / 2,
                frame_dur: 10_000_000 / cfg.fps as i64,
                next_due: i64::MIN / 2,
                pool_size: size,
                last_tex: None,
            })));
            let frames = Arc::new(AtomicU64::new(0));
            let frames2 = frames.clone();
            let cb_state = state.clone();
            let token = pool.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
                move |sender, _| {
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
                    // Take the first frame within a quarter interval of the deadline.
                    if pts < st.next_due - st.frame_dur / 4 {
                        return Ok(());
                    }
                    let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
                    let tex: ID3D11Texture2D = access.GetInterface()?;
                    let (w, h) = (content.Width.max(2) as u32, content.Height.max(2) as u32);
                    st.src = (w, h);
                    // Stamp frames on the even schedule rather than the 165 Hz refresh grid (kept within
                    // a fraction of an interval of the real capture time) so playback cadence is smooth.
                    let stamp = st.next_due.clamp(pts - st.frame_dur / 2, pts + st.frame_dur / 4).max(st.last_pts + 1);
                    match st.conv.convert(&tex, w, h) {
                        Ok(nv12) => {
                            st.last_tex = Some(nv12.clone());
                            if st.enc.submit(Frame { tex: SendCom(nv12), pts: stamp }) {
                                st.last_pts = stamp;
                                st.next_due = if pts > st.next_due + st.frame_dur { pts + st.frame_dur } else { st.next_due + st.frame_dur };
                                frames2.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Err(_) => {}
                    }
                    Ok(())
                },
            ))?;

            // Capture only delivers frames when pixels change; repeat the last frame at a low rate
            // while the target is static so the buffer never has holes.
            let stop = Arc::new(AtomicBool::new(false));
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

            let closed = Arc::new(AtomicBool::new(false));
            let closed2 = closed.clone();
            item.Closed(&TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
                closed2.store(true, Ordering::SeqCst);
                Ok(())
            }))?;

            let capture = pool.CreateCaptureSession(&item)?;
            let _ = capture.SetIsCursorCaptureEnabled(cfg.capture_cursor);
            let _ = capture.SetIsBorderRequired(false);
            capture.StartCapture().context("StartCapture")?;
            Ok(Self { _item: item, capture, pool, token, stop, heartbeat: Some(heartbeat), closed, frames, encoder, size: (dw, dh) })
        }
    }

    pub fn video_type(&self) -> Option<SendCom<windows::Win32::Media::MediaFoundation::IMFMediaType>> {
        self.encoder.out_type.lock().unwrap().as_ref().map(|t| SendCom(t.0.clone()))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.pool.RemoveFrameArrived(self.token);
        let _ = self.capture.Close();
        let _ = self.pool.Close();
        if let Some(h) = self.heartbeat.take() {
            let _ = h.join();
        }
    }
}

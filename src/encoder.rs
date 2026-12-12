use crate::ring::{Packet, Ring};
use anyhow::{Context, Result, anyhow};
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;
use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;
use windows::core::Interface;

/// COM pointers we only touch from one thread at a time, or that are free-threaded.
pub struct SendCom<T>(pub T);
unsafe impl<T> Send for SendCom<T> {}
unsafe impl<T> Sync for SendCom<T> {}
impl<T> SendCom<T> {
    pub fn get(&self) -> &T {
        &self.0
    }
}

pub struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub manager: IMFDXGIDeviceManager,
}

pub fn pack(a: u32, b: u32) -> u64 {
    ((a as u64) << 32) | b as u64
}

pub fn create_gpu() -> Result<Gpu> {
    unsafe {
        let mut device = None;
        let mut context = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
        let device = device.context("no D3D11 device")?;
        let context = context.context("no D3D11 context")?;
        device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);

        let mut token = 0;
        let mut manager = None;
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager = manager.context("no DXGI device manager")?;
        manager.ResetDevice(&device, token)?;
        Ok(Gpu { device, context, manager })
    }
}

/// Converts captured BGRA textures to NV12 (and scales/letterboxes) entirely on the GPU.
pub struct Converter {
    gpu_device: ID3D11Device,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    en: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,
    pool: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    next: usize,
    pub width: u32,
    pub height: u32,
}

impl Converter {
    pub fn new(gpu: &Gpu, src_w: u32, src_h: u32, dst_w: u32, dst_h: u32, fps: u32) -> Result<Self> {
        unsafe {
            let vdev: ID3D11VideoDevice = gpu.device.cast()?;
            let vctx: ID3D11VideoContext = gpu.context.cast()?;
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL { Numerator: fps, Denominator: 1 },
                InputWidth: src_w,
                InputHeight: src_h,
                OutputFrameRate: DXGI_RATIONAL { Numerator: fps, Denominator: 1 },
                OutputWidth: dst_w,
                OutputHeight: dst_h,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let en = vdev.CreateVideoProcessorEnumerator(&desc)?;
            let vp = vdev.CreateVideoProcessor(&en, 0)?;

            // Full-range sRGB-ish BGRA in, studio-range BT.709 NV12 out; matches what we tag the stream with.
            if let Ok(c1) = vctx.cast::<ID3D11VideoContext1>() {
                c1.VideoProcessorSetStreamColorSpace1(&vp, 0, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
                c1.VideoProcessorSetOutputColorSpace1(&vp, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709);
            }

            let mut pool = Vec::new();
            for _ in 0..8 {
                let td = D3D11_TEXTURE2D_DESC {
                    Width: dst_w,
                    Height: dst_h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                    ..Default::default()
                };
                let mut tex = None;
                gpu.device.CreateTexture2D(&td, None, Some(&mut tex))?;
                let tex = tex.context("NV12 texture")?;
                let od = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                };
                let mut view = None;
                vdev.CreateVideoProcessorOutputView(&tex, &en, &od, Some(&mut view))?;
                pool.push((tex, view.context("output view")?));
            }
            Ok(Self { gpu_device: gpu.device.clone(), vdev, vctx, en, vp, pool, next: 0, width: dst_w, height: dst_h })
        }
    }

    pub fn convert(&mut self, src: &ID3D11Texture2D, src_w: u32, src_h: u32) -> Result<ID3D11Texture2D> {
        unsafe {
            let (tex, out_view) = &self.pool[self.next];
            self.next = (self.next + 1) % self.pool.len();

            let id = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut in_view = None;
            self.vdev.CreateVideoProcessorInputView(src, &self.en, &id, Some(&mut in_view))?;
            let in_view = in_view.context("input view")?;

            // Letterbox into the fixed output size so window resizes don't change the stream size.
            let scale = (self.width as f32 / src_w as f32).min(self.height as f32 / src_h as f32);
            let w = ((src_w as f32 * scale) as u32 & !1).max(2);
            let h = ((src_h as f32 * scale) as u32 & !1).max(2);
            let x = (self.width - w) / 2;
            let y = (self.height - h) / 2;
            let dest = RECT { left: x as i32, top: y as i32, right: (x + w) as i32, bottom: (y + h) as i32 };
            let full = RECT { left: 0, top: 0, right: src_w as i32, bottom: src_h as i32 };
            self.vctx.VideoProcessorSetStreamSourceRect(&self.vp, 0, true, Some(&full));
            self.vctx.VideoProcessorSetStreamDestRect(&self.vp, 0, true, Some(&dest));
            let out_full = RECT { left: 0, top: 0, right: self.width as i32, bottom: self.height as i32 };
            self.vctx.VideoProcessorSetOutputTargetRect(&self.vp, true, Some(&out_full));

            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(in_view)),
                ..Default::default()
            };
            let r = self.vctx.VideoProcessorBlt(&self.vp, out_view, 0, std::slice::from_ref(&stream));
            ManuallyDrop::drop(&mut stream.pInputSurface);
            r?;
            let _ = &self.gpu_device;
            Ok(tex.clone())
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Codec {
    H264,
    Hevc,
}

impl Codec {
    pub fn parse(s: &str) -> Self {
        if s.eq_ignore_ascii_case("hevc") || s.eq_ignore_ascii_case("h265") { Codec::Hevc } else { Codec::H264 }
    }
}

pub struct Frame {
    pub tex: SendCom<ID3D11Texture2D>,
    pub pts: i64,
}

pub struct EncoderParams {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub codec: Codec,
}

pub type SharedType = Arc<Mutex<Option<SendCom<IMFMediaType>>>>;

/// Hardware encoder MFT on its own thread; pushes finished packets into the ring.
pub struct Encoder {
    tx: Option<mpsc::SyncSender<Frame>>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    pub out_type: SharedType,
    pub encoder_name: String,
}

impl Encoder {
    pub fn start(gpu: &Gpu, p: &EncoderParams, ring: Arc<Mutex<Ring>>) -> Result<Self> {
        unsafe {
            let (mft, name) = find_encoder(p.codec)?;
            let attrs = mft.GetAttributes()?;
            if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) == 1 {
                attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            }
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, gpu.manager.as_raw() as usize)?;

            let subtype = if p.codec == Codec::Hevc { MFVideoFormat_HEVC } else { MFVideoFormat_H264 };
            let ot = MFCreateMediaType()?;
            ot.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            ot.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
            ot.SetUINT32(&MF_MT_AVG_BITRATE, p.bitrate_kbps * 1000)?;
            set_video_common(&ot, p)?;
            if p.codec == Codec::H264 {
                ot.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            }
            mft.SetOutputType(0, &ot, 0).context("SetOutputType")?;

            if let Ok(api) = mft.cast::<ICodecAPI>() {
                let set = |key: &windows::core::GUID, v: VARIANT| {
                    let _ = api.SetValue(key, &v);
                };
                set(&CODECAPI_AVEncCommonRateControlMode, VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32));
                set(&CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(p.bitrate_kbps * 1000));
                set(&CODECAPI_AVEncMPVGOPSize, VARIANT::from(p.fps));
                set(&CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32));
                set(&CODECAPI_AVLowLatencyMode, VARIANT::from(true));
            }

            let it = MFCreateMediaType()?;
            it.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            it.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            set_video_common(&it, p)?;
            mft.SetInputType(0, &it, 0).context("SetInputType")?;

            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

            let out_type: SharedType = Arc::new(Mutex::new(None));
            let stop = Arc::new(AtomicBool::new(false));
            let (tx, rx) = mpsc::sync_channel::<Frame>(3);
            let dur = 10_000_000i64 / p.fps as i64;
            let codec = p.codec;
            let job = SendCom((mft, rx));
            let (stop2, out_type2) = (stop.clone(), out_type.clone());
            let join = std::thread::Builder::new().name("encoder".into()).spawn(move || {
                let job = job;
                let (mft, rx) = job.0;
                if let Err(e) = run_encoder(&mft, &rx, &ring, &stop2, &out_type2, dur, codec) {
                    eprintln!("encoder stopped: {e:#}");
                }
            })?;
            Ok(Self { tx: Some(tx), stop, join: Some(join), out_type, encoder_name: name })
        }
    }

    /// Non-blocking; drops the frame if the encoder is behind.
    pub fn submit(&self, f: Frame) -> bool {
        self.tx.as_ref().is_some_and(|tx| tx.try_send(f).is_ok())
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.tx.take();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

unsafe fn set_video_common(t: &IMFMediaType, p: &EncoderParams) -> Result<()> {
    unsafe {
        t.SetUINT64(&MF_MT_FRAME_SIZE, pack(p.width, p.height))?;
        t.SetUINT64(&MF_MT_FRAME_RATE, pack(p.fps, 1))?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        Ok(())
    }
}

unsafe fn find_encoder(codec: Codec) -> Result<(IMFTransform, String)> {
    unsafe {
        let sub = if codec == Codec::Hevc { MFVideoFormat_HEVC } else { MFVideoFormat_H264 };
        let out = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: sub };
        let mut acts: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut n = 0u32;
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&out),
            &mut acts,
            &mut n,
        )?;
        if n == 0 || acts.is_null() {
            return Err(anyhow!("no hardware {codec:?} encoder found"));
        }
        let list = std::slice::from_raw_parts(acts, n as usize);
        let mut found = None;
        for a in list.iter().flatten() {
            if let Ok(m) = a.ActivateObject::<IMFTransform>() {
                let mut buf = [0u16; 128];
                let mut len = 0u32;
                let name = if a.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, Some(&mut len)).is_ok() {
                    String::from_utf16_lossy(&buf[..len as usize])
                } else {
                    "hardware encoder".into()
                };
                found = Some((m, name));
                break;
            }
        }
        for a in std::slice::from_raw_parts_mut(acts, n as usize) {
            std::ptr::drop_in_place(a);
        }
        CoTaskMemFree(Some(acts as *const _));
        found.ok_or_else(|| anyhow!("could not activate hardware {codec:?} encoder"))
    }
}

fn run_encoder(
    mft: &IMFTransform,
    rx: &mpsc::Receiver<Frame>,
    ring: &Arc<Mutex<Ring>>,
    stop: &AtomicBool,
    out_type: &SharedType,
    frame_dur: i64,
    codec: Codec,
) -> Result<()> {
    unsafe {
        let events: IMFMediaEventGenerator = mft.cast()?;
        let api = mft.cast::<ICodecAPI>().ok();
        let mut last_key = i64::MIN / 2;
        let mut need_input = 0u32;
        while !stop.load(Ordering::SeqCst) {
            // Drain pending MFT events (async MFT model).
            loop {
                match events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    Ok(ev) => match MF_EVENT_TYPE(ev.GetType()? as i32) {
                        METransformNeedInput => need_input += 1,
                        METransformHaveOutput => {
                            if let Some(pts) = drain_output(mft, ring, out_type, codec)? {
                                last_key = pts;
                            }
                        }
                        _ => {}
                    },
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                    Err(e) => return Err(e.into()),
                }
            }
            if need_input == 0 {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            match rx.recv_timeout(Duration::from_millis(5)) {
                Ok(f) => {
                    // Keep keyframes ~1 s apart in wall time even when the frame rate drops
                    // (static content), so clips can always start close to the requested length.
                    if f.pts - last_key >= 11_000_000 {
                        if let Some(api) = &api {
                            let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32));
                            last_key = f.pts;
                        }
                    }
                    let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &f.tex.0, 0, false)?;
                    let sample = MFCreateSample()?;
                    sample.AddBuffer(&buf)?;
                    sample.SetSampleTime(f.pts)?;
                    sample.SetSampleDuration(frame_dur)?;
                    mft.ProcessInput(0, &sample, 0)?;
                    need_input -= 1;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        Ok(())
    }
}

unsafe fn drain_output(mft: &IMFTransform, ring: &Arc<Mutex<Ring>>, out_type: &SharedType, codec: Codec) -> Result<Option<i64>> {
    unsafe {
        let mut out = MFT_OUTPUT_DATA_BUFFER::default();
        let mut status = 0u32;
        match mft.ProcessOutput(0, std::slice::from_mut(&mut out), &mut status) {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let _events = ManuallyDrop::take(&mut out.pEvents);
        let Some(sample) = ManuallyDrop::take(&mut out.pSample) else { return Ok(None) };

        let pts = sample.GetSampleTime()?;
        let dur = sample.GetSampleDuration().unwrap_or(0);
        let key = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) == 1;
        let buf = sample.ConvertToContiguousBuffer()?;
        let (mut ptr, mut len) = (std::ptr::null_mut(), 0u32);
        buf.Lock(&mut ptr, None, Some(&mut len))?;
        let raw = std::slice::from_raw_parts(ptr, len as usize);

        let nals = split_nals(raw);
        let is_param = |n: &[u8]| match codec {
            Codec::H264 => matches!(n[0] & 0x1f, 7 | 8),
            Codec::Hevc => matches!((n[0] >> 1) & 0x3f, 32..=34),
        };
        let is_aud = |n: &[u8]| match codec {
            Codec::H264 => n[0] & 0x1f == 9,
            Codec::Hevc => (n[0] >> 1) & 0x3f == 35,
        };

        // The encoder's own output type can disagree with the parameter sets it really emits,
        // so build the track's sequence header from the first in-band SPS/PPS instead.
        {
            let mut slot = out_type.lock().unwrap();
            if slot.is_none() && key {
                let mut header = Vec::new();
                for n in nals.iter().filter(|n| is_param(n)) {
                    header.extend_from_slice(&[0, 0, 0, 1]);
                    header.extend_from_slice(n);
                }
                if !header.is_empty() {
                    let cur = mft.GetOutputCurrentType(0)?;
                    let t = MFCreateMediaType()?;
                    cur.CopyAllItems(&t)?;
                    t.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &header)?;
                    *slot = Some(SendCom(t));
                }
            }
        }

        // Keep Annex B (the MP4 sink converts it); drop AUDs and in-band parameter sets.
        let mut data = Vec::with_capacity(raw.len());
        for n in nals.iter().filter(|n| !is_param(n) && !is_aud(n)) {
            data.extend_from_slice(&[0, 0, 0, 1]);
            data.extend_from_slice(n);
        }
        buf.Unlock()?;
        if data.is_empty() {
            return Ok(None);
        }
        ring.lock().unwrap().push(0, Packet { data: Arc::from(data), pts, dur, key });
        Ok(key.then_some(pts))
    }
}

/// Splits an Annex B buffer into NAL units without start codes.
fn split_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut nals = Vec::with_capacity(starts.len());
    for (n, &begin) in starts.iter().enumerate() {
        let mut end = starts.get(n + 1).map_or(data.len(), |next| next - 3);
        while end > begin && data[end - 1] == 0 {
            end -= 1;
        }
        if end > begin {
            nals.push(&data[begin..end]);
        }
    }
    nals
}

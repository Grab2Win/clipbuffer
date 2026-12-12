use crate::capture::qpc_100ns;
use crate::config;
use crate::encoder::SendCom;
use crate::ring::{Packet, Ring};
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;
use windows::core::{Interface, PWSTR};

const RATE: u32 = 48_000;
const CH: usize = 2;
const FRAME: usize = 1024; // AAC frame length in samples
const FRAME_100NS: i64 = FRAME as i64 * 10_000_000 / RATE as i64;
// How far behind "now" a stream may be before we fill it with silence.
const PAD_MARGIN: i64 = 1_000_000;
const RESYNC: i64 = 300_000;

pub type AudioType = Arc<Mutex<Option<SendCom<IMFMediaType>>>>;

/// Captures system output (loopback) and microphone, mixes them to one AAC track,
/// and appends the packets to ring track 1 on the same QPC clock as the video.
pub struct Audio {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    pub media_type: AudioType,
}

impl Audio {
    pub fn start(cfg: &config::Audio, ring: Arc<Mutex<Ring>>) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let media_type: AudioType = Arc::new(Mutex::new(None));
        let (s2, t2, cfg) = (stop.clone(), media_type.clone(), cfg.clone());
        let join = std::thread::Builder::new().name("audio".into()).spawn(move || unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            if let Err(e) = run(&cfg, &ring, &s2, &t2) {
                crate::app::log(&format!("audio stopped: {e:#}"));
            }
        })?;
        Ok(Self { stop, join: Some(join), media_type })
    }

    pub fn media_type(&self) -> Option<SendCom<IMFMediaType>> {
        self.media_type.lock().unwrap().as_ref().map(|t| SendCom(t.0.clone()))
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

struct Stream {
    capture: bool,
    enabled: bool,
    gain: f32,
    client: Option<(IAudioClient, IAudioCaptureClient)>,
    dev_id: String,
    fifo: VecDeque<f32>,
    pushed: u64,
    last_check: Instant,
}

impl Stream {
    fn new(capture: bool, enabled: bool, gain: f32) -> Self {
        Self { capture, enabled, gain, client: None, dev_id: String::new(), fifo: VecDeque::new(), pushed: 0, last_check: Instant::now() - Duration::from_secs(10) }
    }

    fn expected(&self, t0: i64) -> i64 {
        t0 + (self.pushed as i128 * 10_000_000 / RATE as i128) as i64
    }

    fn pad(&mut self, frames: usize) {
        self.fifo.extend(std::iter::repeat_n(0.0, frames * CH));
        self.pushed += frames as u64;
    }

    // (Re)opens the default device when none is open or the default endpoint changed.
    unsafe fn refresh(&mut self, en: &IMMDeviceEnumerator) {
        unsafe {
            if !self.enabled || self.last_check.elapsed() < Duration::from_secs(2) {
                return;
            }
            self.last_check = Instant::now();
            let flow = if self.capture { eCapture } else { eRender };
            let Ok(dev) = en.GetDefaultAudioEndpoint(flow, eConsole) else {
                self.client = None;
                return;
            };
            let id = dev.GetId().map(|p| take_pwstr(p)).unwrap_or_default();
            if self.client.is_some() && id == self.dev_id {
                return;
            }
            self.client = open(&dev, self.capture).ok();
            self.dev_id = id;
        }
    }

    unsafe fn drain(&mut self, t0: i64) {
        unsafe {
            let Some(cap) = self.client.as_ref().map(|c| c.1.clone()) else { return };
            loop {
                let n = match cap.GetNextPacketSize() {
                    Ok(n) => n,
                    Err(_) => {
                        self.client = None;
                        self.dev_id.clear();
                        return;
                    }
                };
                if n == 0 {
                    return;
                }
                let (mut data, mut frames, mut flags, mut qpc) = (std::ptr::null_mut(), 0u32, 0u32, 0u64);
                if cap.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc)).is_err() {
                    return;
                }
                let frames = frames as usize;
                let diff = qpc as i64 - self.expected(t0);
                if diff > RESYNC {
                    self.pad((diff as i128 * RATE as i128 / 10_000_000) as usize);
                }
                if diff >= -RESYNC {
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                        self.pad(frames);
                    } else {
                        let samples = std::slice::from_raw_parts(data as *const f32, frames * CH);
                        let g = self.gain;
                        self.fifo.extend(samples.iter().map(|s| s * g));
                        self.pushed += frames as u64;
                    }
                }
                let _ = cap.ReleaseBuffer(frames as u32);
            }
        }
    }
}

unsafe fn take_pwstr(p: PWSTR) -> String {
    unsafe {
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

unsafe fn open(dev: &IMMDevice, capture: bool) -> Result<(IAudioClient, IAudioCaptureClient)> {
    unsafe {
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
        let wfx = WAVEFORMATEX {
            wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
            nChannels: CH as u16,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * CH as u32 * 4,
            nBlockAlign: (CH * 4) as u16,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        let mut flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        if !capture {
            flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
        }
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &wfx, None)?;
        let cap: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        Ok((client, cap))
    }
}

unsafe fn make_encoder(kbps: u32, ty: &AudioType) -> Result<IMFTransform> {
    unsafe {
        let mft: IMFTransform = CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER)?;
        let out = MFCreateMediaType()?;
        out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        out.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
        out.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        out.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
        out.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CH as u32)?;
        // The AAC encoder only accepts 96/128/160/192 kbps at 48 kHz stereo.
        let kbps = [96u32, 128, 160, 192].into_iter().min_by_key(|k| k.abs_diff(kbps)).unwrap();
        out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, kbps * 1000 / 8)?;
        out.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
        out.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?;
        mft.SetOutputType(0, &out, 0).context("AAC output type")?;

        let inp = MFCreateMediaType()?;
        inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        inp.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
        inp.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        inp.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
        inp.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CH as u32)?;
        inp.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, (CH * 2) as u32)?;
        inp.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, RATE * CH as u32 * 2)?;
        mft.SetInputType(0, &inp, 0).context("AAC input type")?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        *ty.lock().unwrap() = Some(SendCom(mft.GetOutputCurrentType(0)?));
        Ok(mft)
    }
}

unsafe fn encode(mft: &IMFTransform, pcm: &[i16], next_pts: &mut i64, ring: &Arc<Mutex<Ring>>) -> Result<()> {
    unsafe {
        let bytes = pcm.len() * 2;
        let buf = MFCreateMemoryBuffer(bytes as u32)?;
        let (mut p, mut _max) = (std::ptr::null_mut(), 0u32);
        buf.Lock(&mut p, Some(&mut _max), None)?;
        std::ptr::copy_nonoverlapping(pcm.as_ptr() as *const u8, p, bytes);
        buf.Unlock()?;
        buf.SetCurrentLength(bytes as u32)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buf)?;
        let frames = (pcm.len() / CH) as i64;
        sample.SetSampleTime(*next_pts)?;
        sample.SetSampleDuration(frames * 10_000_000 / RATE as i64)?;
        mft.ProcessInput(0, &sample, 0)?;

        loop {
            let info = mft.GetOutputStreamInfo(0)?;
            let out_buf = MFCreateMemoryBuffer(info.cbSize.max(8192))?;
            let out_sample = MFCreateSample()?;
            out_sample.AddBuffer(&out_buf)?;
            let mut out = MFT_OUTPUT_DATA_BUFFER { pSample: std::mem::ManuallyDrop::new(Some(out_sample)), ..Default::default() };
            let mut status = 0u32;
            let r = mft.ProcessOutput(0, std::slice::from_mut(&mut out), &mut status);
            let sample = std::mem::ManuallyDrop::take(&mut out.pSample);
            let _ev = std::mem::ManuallyDrop::take(&mut out.pEvents);
            match r {
                Ok(()) => {
                    let Some(s) = sample else { break };
                    let b = s.ConvertToContiguousBuffer()?;
                    let (mut ptr, mut len) = (std::ptr::null_mut(), 0u32);
                    b.Lock(&mut ptr, None, Some(&mut len))?;
                    let data: Arc<[u8]> = Arc::from(std::slice::from_raw_parts(ptr, len as usize));
                    b.Unlock()?;
                    ring.lock().unwrap().push(1, Packet { data, pts: *next_pts, dur: FRAME_100NS, key: true });
                    *next_pts += FRAME_100NS;
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
}

unsafe fn run(cfg: &config::Audio, ring: &Arc<Mutex<Ring>>, stop: &AtomicBool, ty: &AudioType) -> Result<()> {
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let mft = make_encoder(cfg.bitrate_kbps, ty)?;
        let t0 = qpc_100ns();
        let mut next_pts = t0;
        let mut streams = [Stream::new(false, cfg.system, cfg.system_gain), Stream::new(true, cfg.microphone, cfg.microphone_gain)];
        let active: Vec<usize> = (0..2).filter(|&i| streams[i].enabled).collect();
        if active.is_empty() {
            return Ok(());
        }
        let mut pcm = vec![0i16; FRAME * CH];

        while !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
            let now = qpc_100ns();
            for &i in &active {
                let s = &mut streams[i];
                s.refresh(&en);
                s.drain(t0);
                // Idle or missing devices still advance with the clock so the mix stays continuous.
                let behind = now - PAD_MARGIN - s.expected(t0);
                if behind > 0 {
                    s.pad((behind as i128 * RATE as i128 / 10_000_000) as usize);
                }
            }
            while active.iter().all(|&i| streams[i].fifo.len() >= FRAME * CH) {
                for (n, out) in pcm.iter_mut().enumerate() {
                    let _ = n;
                    let mut sum = 0.0f32;
                    for &i in &active {
                        sum += streams[i].fifo.pop_front().unwrap_or(0.0);
                    }
                    *out = (sum.clamp(-1.0, 1.0) * 32767.0) as i16;
                }
                encode(&mft, &pcm, &mut next_pts, ring)?;
            }
        }
        for &i in &active {
            if let Some((c, _)) = &streams[i].client {
                let _ = c.Stop();
            }
        }
        Ok(())
    }
}

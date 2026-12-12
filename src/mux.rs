use crate::encoder::SendCom;
use crate::ring::Snapshot;
use anyhow::{Context, Result};
use std::path::Path;
use windows::Win32::Media::MediaFoundation::*;
use windows::core::{HSTRING, Interface};

pub struct AudioTrack {
    pub media_type: SendCom<IMFMediaType>,
}

/// Writes already-encoded packets into an MP4 without re-encoding. Takes ~100 ms.
pub fn write_clip(path: &Path, video_type: &IMFMediaType, audio: &[IMFMediaType], snap: &Snapshot) -> Result<()> {
    unsafe {
        let attrs = {
            let mut a = None;
            MFCreateAttributes(&mut a, 2)?;
            let a = a.context("attributes")?;
            a.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
            a.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
            a
        };
        let writer = MFCreateSinkWriterFromURL(&HSTRING::from(path.as_os_str()), None, &attrs)?;

        let v_idx = writer.AddStream(video_type)?;
        writer.SetInputMediaType(v_idx, video_type, None).context("video passthrough type")?;
        let mut idx = vec![v_idx];
        for t in audio {
            let i = writer.AddStream(t)?;
            writer.SetInputMediaType(i, t, None).context("audio passthrough type")?;
            idx.push(i);
        }
        writer.BeginWriting()?;

        // Interleave by timestamp so the MP4 stays seekable.
        let mut cursors = vec![0usize; snap.tracks.len()];
        loop {
            let mut best: Option<(usize, i64)> = None;
            for (t, c) in cursors.iter().enumerate() {
                if let Some(p) = snap.tracks[t].get(*c) {
                    if best.is_none_or(|(_, b)| p.pts < b) {
                        best = Some((t, p.pts));
                    }
                }
            }
            let Some((t, _)) = best else { break };
            let p = &snap.tracks[t][cursors[t]];
            cursors[t] += 1;

            let buf = MFCreateMemoryBuffer(p.data.len() as u32)?;
            let (mut ptr, mut max) = (std::ptr::null_mut(), 0u32);
            buf.Lock(&mut ptr, Some(&mut max), None)?;
            std::ptr::copy_nonoverlapping(p.data.as_ptr(), ptr, p.data.len());
            buf.Unlock()?;
            buf.SetCurrentLength(p.data.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buf)?;
            // Audio that starts slightly before the first keyframe is clamped to zero.
            sample.SetSampleTime((p.pts - snap.start).max(0))?;
            sample.SetSampleDuration(p.dur)?;
            if p.key || t > 0 {
                sample.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
            }
            writer.WriteSample(idx[t], &sample).with_context(|| format!("WriteSample track {t} pts {}", p.pts))?;
        }
        writer.Finalize().context("Finalize")?;
        let _ = writer.cast::<IMFSinkWriter>();
        Ok(())
    }
}

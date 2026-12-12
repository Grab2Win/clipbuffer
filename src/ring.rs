use std::collections::VecDeque;
use std::sync::Arc;

/// One encoded access unit / audio frame. Cloning is cheap (shared bytes).
#[derive(Clone)]
pub struct Packet {
    pub data: Arc<[u8]>,
    /// Presentation time in 100 ns units on the shared capture clock.
    pub pts: i64,
    pub dur: i64,
    pub key: bool,
}

/// Rolling window of already-encoded packets. Track 0 is video; others are audio.
/// Memory use is bitrate * window (about 75 MB for 30 s at 20 Mbps).
pub struct Ring {
    window: i64,
    tracks: Vec<VecDeque<Packet>>,
}

pub struct Snapshot {
    pub start: i64,
    pub tracks: Vec<Vec<Packet>>,
}

impl Ring {
    pub fn new(tracks: usize, seconds: u32) -> Self {
        Self { window: seconds as i64 * 10_000_000, tracks: vec![VecDeque::new(); tracks] }
    }

    pub fn set_seconds(&mut self, seconds: u32) {
        self.window = seconds as i64 * 10_000_000;
    }

    pub fn clear(&mut self) {
        self.tracks.iter_mut().for_each(VecDeque::clear);
    }

    pub fn push(&mut self, track: usize, p: Packet) {
        let pts = p.pts;
        self.tracks[track].push_back(p);
        if track == 0 {
            self.trim_video(pts);
        } else {
            self.trim_audio(track);
        }
    }

    // Drop whole GOPs from the front while the remaining video still covers the window.
    fn trim_video(&mut self, newest: i64) {
        let cutoff = newest - self.window;
        let v = &mut self.tracks[0];
        let keep_from = v.iter().rposition(|p| p.key && p.pts <= cutoff).unwrap_or(0);
        if keep_from > 0 {
            v.drain(..keep_from);
            for t in 1..self.tracks.len() {
                self.trim_audio(t);
            }
        }
    }

    fn trim_audio(&mut self, track: usize) {
        let Some(start) = self.tracks[0].front().map(|p| p.pts) else { return };
        let a = &mut self.tracks[track];
        while a.front().is_some_and(|p| p.pts + p.dur <= start) {
            a.pop_front();
        }
    }

    /// Returns the last `seconds` of media, starting at a keyframe.
    pub fn snapshot(&self, seconds: u32) -> Option<Snapshot> {
        let video = &self.tracks[0];
        let newest = video.back()?.pts;
        let cutoff = newest - seconds as i64 * 10_000_000;
        let from = video.iter().rposition(|p| p.key && p.pts <= cutoff).or_else(|| video.iter().position(|p| p.key))?;
        let start = video[from].pts;
        let mut tracks = Vec::with_capacity(self.tracks.len());
        tracks.push(video.iter().skip(from).cloned().collect());
        for a in &self.tracks[1..] {
            tracks.push(a.iter().filter(|p| p.pts + p.dur > start).cloned().collect());
        }
        Some(Snapshot { start, tracks })
    }
}

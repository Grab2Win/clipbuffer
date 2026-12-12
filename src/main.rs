#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod audio;
mod capture;
mod config;
mod cursor;
mod duplication;
mod encoder;
mod hotkey;
mod mux;
mod ring;
mod settings;

use anyhow::{Context, Result};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint};
use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_FULL, MFStartup};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

fn main() -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
    }
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--selftest") {
        let secs: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(8);
        return selftest(secs);
    }
    let r = app::run();
    if let Err(e) = &r {
        app::log(&format!("fatal: {e:#}"));
    }
    r
}

fn selftest(secs: u64) -> Result<()> {
    let mut cfg = config::Config::load()?;
    cfg.clip_seconds = 5;
    let gpu = encoder::create_gpu()?;
    let ring = Arc::new(Mutex::new(ring::Ring::new(1, cfg.clip_seconds + 2)));
    let mon = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
    let canvas = app::canvas_for_monitor(mon, cfg.max_height);
    let session = capture::Session::start(&gpu, capture::Source::Monitor(mon.0 as isize), canvas, &cfg, ring.clone())?;
    println!("capturing {}x{} with {}", session.size.0, session.size.1, session.encoder.encoder_name);
    std::thread::sleep(Duration::from_secs(secs));
    println!("frames submitted: {}", session.frames.load(std::sync::atomic::Ordering::Relaxed));
    let snap = ring.lock().unwrap().snapshot(cfg.clip_seconds).context("no video in buffer yet")?;
    println!("packets in clip: {}", snap.tracks[0].len());
    let vt = session.video_type().context("encoder produced no output type")?;
    let out = std::env::temp_dir().join("clipbuffer_selftest.mp4");
    mux::write_clip(&out, &vt.0, &[], &snap)?;
    println!("saved {}", out.display());
    Ok(())
}

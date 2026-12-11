//! The Windows replay buffer: the screen (Desktop Duplication, hardware H.264) and every audio
//! track (WASAPI loopback, per process tree) are captured on one clock into memory. Saving a clip
//! muxes the last N seconds into an MP4 without re-encoding the video.

use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as gst_app;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const RATE: u64 = 48_000;
const FRAME_BYTES: usize = 4; // S16LE stereo
const RAW_CAPS: &str = "audio/x-raw,format=S16LE,rate=48000,channels=2,layout=interleaved";

/// What one audio track records.
#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    /// Everything that plays, except the separated apps.
    Desktop { except: Vec<String> },
    /// One program (and its child processes), by exe name without ".exe".
    App(String),
    Mic,
}

struct Packet {
    rt: u64,
    buf: gst::Buffer,
    key: bool,
}

#[derive(Default)]
struct VideoRing {
    caps: Option<gst::Caps>,
    packets: VecDeque<Packet>,
    last: Option<Instant>,
    /// Frames were dropped: the next one kept has to be a keyframe.
    need_key: bool,
}

struct Track {
    source: Source,
    ring: Mutex<VecDeque<(u64, gst::Buffer)>>,
    pipeline: Mutex<Option<gst::Pipeline>>,
    /// The processes captured (App, Desktop with several apps apart) or left out (Desktop) by the running pipeline.
    pids: Mutex<Vec<u32>>,
    rec: Mutex<Option<Feeder>>,
}

/// Turns timestamped raw audio chunks into a gapless stream from `t0`: silence fills gaps, overlaps are cut.
struct Feeder {
    src: gst_app::AppSrc,
    t0: u64,
    cursor: u64,
}

impl Feeder {
    fn new(src: gst_app::AppSrc, t0: u64) -> Feeder {
        Feeder { src, t0, cursor: 0 }
    }

    fn sample_at(&self, rt: u64) -> u64 {
        rt.saturating_sub(self.t0) * RATE / 1_000_000_000
    }

    fn push_raw(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let frames = (data.len() / FRAME_BYTES) as u64;
        let mut b = gst::Buffer::from_mut_slice(data.to_vec());
        {
            let b = b.get_mut().unwrap();
            b.set_pts(gst::ClockTime::from_nseconds(self.cursor * 1_000_000_000 / RATE));
            b.set_duration(gst::ClockTime::from_nseconds(frames * 1_000_000_000 / RATE));
        }
        self.cursor += frames;
        let _ = self.src.push_buffer(b);
    }

    fn silence_to(&mut self, sample: u64) {
        while self.cursor < sample {
            let n = (sample - self.cursor).min(RATE / 2) as usize;
            self.push_raw(&vec![0u8; n * FRAME_BYTES]);
        }
    }

    fn push(&mut self, rt: u64, buf: &gst::Buffer) {
        let Ok(map) = buf.map_readable() else { return };
        let mut data = map.as_slice();
        let start = rt as i128 - self.t0 as i128;
        let start = if start < 0 {
            // Starts before t0: drop the part before it.
            let skip = ((-start) as u64 * RATE / 1_000_000_000) as usize * FRAME_BYTES;
            if skip >= data.len() {
                return;
            }
            data = &data[skip..];
            0
        } else {
            start as u64 * RATE / 1_000_000_000
        };
        // Up to 2 ms of jitter is normal; more is a gap (silence) or an overlap (cut).
        if start > self.cursor + RATE / 500 {
            self.silence_to(start);
        } else if start + (RATE / 500) < self.cursor {
            let cut = ((self.cursor - start) as usize * FRAME_BYTES).min(data.len());
            data = &data[cut..];
        }
        self.push_raw(data);
    }
}

struct Recording {
    pipeline: gst::Pipeline,
    video: gst_app::AppSrc,
    t0: u64,
    out: PathBuf,
}

struct Shared {
    clock: gst::Clock,
    base: gst::ClockTime,
    keep: u64,
    fps: u32,
    kbps: u32,
    encoder: Mutex<Option<(String, bool)>>,
    video: Mutex<VideoRing>,
    video_pipe: Mutex<Option<gst::Pipeline>>,
    tracks: Vec<Track>,
    recording: Mutex<Option<Recording>>,
    stop: AtomicBool,
    /// Last time the screen capture failed to start (ns since UNIX epoch / 1e6), for the status.
    video_error: Mutex<Option<String>>,
    frames: AtomicU64,
    captured: AtomicU64,
}

pub struct Engine {
    shared: Arc<Shared>,
    watcher: Option<std::thread::JoinHandle<()>>,
}

fn now_rt(s: &Shared) -> u64 {
    s.clock.time().nseconds().saturating_sub(s.base.nseconds())
}

/// One element with only the properties it has and the values it accepts (encoders differ in what
/// they offer: `tune` is "zerolatency" on x264enc but "ultra-low-latency" on NVIDIA's encoders). The
/// first accepted value of a property wins; values it doesn't take are skipped.
fn element(factory: &str, props: &[(&str, String)]) -> Option<gst::Element> {
    let e = gst::ElementFactory::make(factory).build().ok()?;
    let mut done: Vec<&str> = vec![];
    for (k, v) in props {
        if done.contains(k) {
            continue;
        }
        let Some(pspec) = e.find_property(k) else { continue };
        if !pspec.flags().contains(gst::glib::ParamFlags::WRITABLE) {
            continue;
        }
        match <gst::glib::Value as gst::prelude::GstValueExt>::deserialize(v, pspec.value_type()) {
            Ok(value) if pspec.value_type() == value.type_() || value.type_().is_a(pspec.value_type()) => {
                e.set_property_from_value(k, &value);
                done.push(k);
            }
            _ => eprintln!("{factory}: skipping {k}={v} (not supported here)"),
        }
    }
    Some(e)
}

/// H.264 encoders, best first: NVIDIA, Intel, AMD, Media Foundation (Qualcomm and others), then CPU.
const ENCODERS: &[&str] = &["nvd3d11h264enc", "nvh264enc", "qsvh264enc", "amfh264enc", "mfh264enc", "x264enc", "openh264enc"];

fn encoder(name: &str, fps: u32, kbps: u32) -> Option<gst::Element> {
    let gop = fps.max(1).to_string();
    let bitrate = if name == "openh264enc" { (kbps * 1000).to_string() } else { kbps.to_string() };
    let props: Vec<(&str, String)> = vec![
        ("bitrate", bitrate),
        ("rc-mode", "cbr".into()),
        ("rate-control", if name == "openh264enc" { "bitrate".into() } else { "cbr".into() }),
        ("pass", "cbr".into()),
        ("gop-size", gop.clone()),
        ("key-int-max", gop),
        ("bframes", "0".into()),
        ("b-frames", "0".into()),
        ("low-latency", "true".into()),
        ("zerolatency", "true".into()),
        ("tune", "zerolatency".into()),
        ("tune", "ultra-low-latency".into()),
        ("tune", "low-latency".into()),
        ("speed-preset", "superfast".into()),
        ("complexity", "low".into()),
    ];
    element(name, &props)
}

fn video_pipeline(s: &Arc<Shared>, enc_name: &str, gpu_memory: bool) -> Option<gst::Pipeline> {
    let p = gst::Pipeline::new();
    // CLIPS_TEST_SCREEN: a moving test picture instead of the screen (tests on a locked or headless machine).
    let src = if std::env::var_os("CLIPS_TEST_SCREEN").is_some() {
        gst::parse::bin_from_description("videotestsrc is-live=true pattern=ball ! video/x-raw,width=1920,height=1080 ! d3d11upload", true).ok()?.upcast()
    } else {
        element("d3d11screencapturesrc", &[("show-cursor", "true".into())])?
    };
    // Count captured pictures, to tell a blocked screen from an encoder that doesn't work.
    let counter = Arc::downgrade(s);
    src.static_pad("src")?.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        if let Some(s) = counter.upgrade() {
            s.captured.fetch_add(1, Ordering::Relaxed);
        }
        gst::PadProbeReturn::Ok
    });
    let rate = gst::Caps::builder("video/x-raw").features(["memory:D3D11Memory"]).field("framerate", gst::Fraction::new(s.fps as i32, 1)).build();
    let f1 = element("capsfilter", &[])?;
    f1.set_property("caps", &rate);
    // Some screens deliver pictures off the frame grid, even out of order; this keeps the file at a steady rate.
    // A capture restarts on a clock that has run for hours: begin at its first picture, and leave long
    // gaps (the PC slept) alone, instead of making up a picture for every moment in between.
    let steady = element("videorate", &[("skip-to-first", "true".into()), ("max-duplication-time", "1000000000".into())])?;
    let q = element("queue", &[("max-size-buffers", "3".into()), ("max-size-bytes", "0".into()), ("max-size-time", "0".into()), ("leaky", "downstream".into())])?;
    let conv = element("d3d11convert", &[])?;
    let nv12 = gst::Caps::builder("video/x-raw").features(["memory:D3D11Memory"]).field("format", "NV12").build();
    let f2 = element("capsfilter", &[])?;
    f2.set_property("caps", &nv12);
    let enc = encoder(enc_name, s.fps, s.kbps)?;
    let parse = element("h264parse", &[])?;
    let f3 = element("capsfilter", &[])?;
    f3.set_property("caps", gst::Caps::builder("video/x-h264").field("stream-format", "avc").field("alignment", "au").build());
    let sink = gst_app::AppSink::builder().sync(false).max_buffers(30).drop(false).build();
    let mut chain = vec![src, f1, steady, q, conv, f2];
    if !gpu_memory {
        chain.push(element("d3d11download", &[])?);
        let f = element("capsfilter", &[])?;
        f.set_property("caps", gst::Caps::builder("video/x-raw").field("format", "NV12").build());
        chain.push(f);
    }
    chain.extend([enc, parse, f3, sink.clone().upcast()]);
    p.add_many(&chain).ok()?;
    gst::Element::link_many(&chain).ok()?;

    let sh = Arc::downgrade(s);
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let Some(s) = sh.upgrade() else { return Err(gst::FlowError::Flushing) };
                let (Some(buf), Some(caps)) = (sample.buffer_owned(), sample.caps_owned()) else { return Ok(gst::FlowSuccess::Ok) };
                let seg = sample.segment().and_then(|g| g.downcast_ref::<gst::ClockTime>().cloned());
                let Some(rt) = seg.and_then(|g| g.to_running_time(buf.pts())).map(|t| t.nseconds()) else { return Ok(gst::FlowSuccess::Ok) };
                let key = !buf.flags().contains(gst::BufferFlags::DELTA_UNIT);
                s.frames.fetch_add(1, Ordering::Relaxed);
                let mut v = s.video.lock().unwrap();
                // A new screen size or encoder: older frames can't go in the same file.
                if v.caps.as_ref().is_some_and(|c| c != &caps) {
                    v.packets.clear();
                }
                // Time only moves forward: an older frame would sit in the middle of the buffer, past the
                // trimming below, which looks at the front.
                if v.packets.back().is_some_and(|p| rt < p.rt) {
                    v.need_key = true;
                    return Ok(gst::FlowSuccess::Ok);
                }
                if (v.packets.is_empty() || v.need_key) && !key {
                    return Ok(gst::FlowSuccess::Ok);
                }
                v.need_key = false;
                v.caps = Some(caps);
                v.last = Some(Instant::now());
                if let Some(r) = s.recording.lock().unwrap().as_ref() {
                    let _ = r.video.push_buffer(rebase(&buf, rt, r.t0));
                }
                v.packets.push_back(Packet { rt, buf, key });
                let cutoff = rt.saturating_sub(s.keep);
                while v.packets.front().is_some_and(|p| p.rt < cutoff) {
                    v.packets.pop_front();
                }
                while v.packets.front().is_some_and(|p| !p.key) {
                    v.packets.pop_front();
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    Some(p)
}

/// The same encoded frame, timed from `t0`.
fn rebase(buf: &gst::Buffer, rt: u64, t0: u64) -> gst::Buffer {
    let mut b = buf.copy();
    {
        let b = b.get_mut().unwrap();
        let t = gst::ClockTime::from_nseconds(rt.saturating_sub(t0));
        b.set_pts(t);
        b.set_dts(t);
    }
    b
}

fn start(p: &gst::Pipeline, s: &Shared) -> bool {
    p.use_clock(Some(&s.clock));
    p.set_start_time(gst::ClockTime::NONE);
    p.set_base_time(s.base);
    p.set_state(gst::State::Playing).is_ok()
}

fn stop_pipeline(p: Option<gst::Pipeline>) {
    if let Some(p) = p {
        let _ = p.set_state(gst::State::Null);
    }
}

/// True if the pipeline's bus has an error since the last check (also drains the bus).
fn failed(p: &gst::Pipeline) -> Option<String> {
    let bus = p.bus()?;
    let mut err = None;
    while let Some(m) = bus.pop() {
        if let gst::MessageView::Error(e) = m.view() {
            err = Some(format!("{} ({})", e.error(), e.debug().unwrap_or_default()));
        }
    }
    err
}

/// Find a working encoder and start the screen capture with it.
fn start_video(s: &Arc<Shared>) -> Result<(), String> {
    let known = s.encoder.lock().unwrap().clone();
    let candidates: Vec<(String, bool)> = match known {
        Some(k) => vec![k],
        None => ENCODERS
            .iter()
            .filter(|e| gst::ElementFactory::find(e).is_some())
            .flat_map(|e| {
                let cpu = matches!(*e, "x264enc" | "openh264enc");
                if cpu { vec![(e.to_string(), false)] } else { vec![(e.to_string(), true), (e.to_string(), false)] }
            })
            .collect(),
    };
    let mut last_err = "No H.264 encoder found".to_string();
    for (name, gpu) in candidates {
        let Some(p) = video_pipeline(s, &name, gpu) else {
            last_err = format!("{name} doesn't fit the capture");
            continue;
        };
        let before = s.frames.load(Ordering::Relaxed);
        let captured = s.captured.load(Ordering::Relaxed);
        if !start(&p, s) {
            last_err = failed(&p).unwrap_or_else(|| format!("{name} didn't start"));
            stop_pipeline(Some(p));
            continue;
        }
        // Working means encoded frames arrive.
        let t = Instant::now();
        let mut ok = false;
        while t.elapsed() < Duration::from_secs(6) {
            if let Some(e) = failed(&p) {
                last_err = e;
                break;
            }
            if s.frames.load(Ordering::Relaxed) > before + 2 {
                ok = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // Nothing captured at all: the screen is blocked (lock screen, a secure prompt); another encoder won't help.
        if !ok && s.captured.load(Ordering::Relaxed) == captured && failed(&p).is_none() {
            stop_pipeline(Some(p));
            let e = "The screen can't be recorded right now (it's locked or showing a secure prompt). Trying again…".to_string();
            *s.video_error.lock().unwrap() = Some(e.clone());
            return Err(e);
        }
        if ok {
            eprintln!("capture: video with {name} ({})", if gpu { "GPU memory" } else { "system memory" });
            *s.encoder.lock().unwrap() = Some((name, gpu));
            *s.video_pipe.lock().unwrap() = Some(p);
            *s.video_error.lock().unwrap() = None;
            return Ok(());
        }
        stop_pipeline(Some(p));
    }
    *s.video_error.lock().unwrap() = Some(last_err.clone());
    Err(last_err)
}

/// Desktop with several apps apart: Windows can leave only one process tree out of a loopback capture, so
/// it is the mix of every other program with sound open instead.
fn mixes(source: &Source) -> bool {
    matches!(source, Source::Desktop { except } if except.len() > 1)
}

fn loopback(mode: &str, pid: u32) -> Option<gst::Element> {
    element("wasapi2src", &[("low-latency", "true".into()), ("loopback", "true".into()), ("loopback-mode", mode.into()), ("loopback-target-pid", pid.to_string())])
}

fn audio_pipeline(s: &Arc<Shared>, i: usize, pids: &[u32]) -> Option<gst::Pipeline> {
    let t = &s.tracks[i];
    let p = gst::Pipeline::new();
    let src = match (&t.source, pids) {
        (Source::Mic, _) => element("wasapi2src", &[("low-latency", "true".into())])?,
        (Source::App(_), []) => return None,
        (Source::App(_), [pid, ..]) => loopback("include-process-tree", *pid)?,
        (d, pids) if mixes(d) => {
            if pids.is_empty() {
                return None;
            }
            // Its first sound is when it starts. By default that is the clock's zero: a mix restarted hours
            // into Instant Replay put out hours of silence at once (about 1 GB of memory per hour).
            let mix = element("audiomixer", &[("start-time-selection", "first".into())])?;
            p.add(&mix).ok()?;
            for pid in pids {
                let chain = [loopback("include-process-tree", *pid)?, element("audioconvert", &[])?, element("audioresample", &[])?];
                p.add_many(&chain).ok()?;
                gst::Element::link_many(&chain).ok()?;
                chain[2].link(&mix).ok()?;
            }
            mix
        }
        (_, []) => element("wasapi2src", &[("low-latency", "true".into()), ("loopback", "true".into())])?,
        (_, [pid, ..]) => loopback("exclude-process-tree", *pid)?,
    };
    let conv = element("audioconvert", &[])?;
    let res = element("audioresample", &[])?;
    let sink = gst_app::AppSink::builder().caps(&RAW_CAPS.parse::<gst::Caps>().ok()?).sync(false).build();
    if src.parent().is_none() {
        p.add(&src).ok()?;
    }
    p.add_many([&conv, &res, sink.upcast_ref()]).ok()?;
    gst::Element::link_many([&src, &conv, &res, sink.upcast_ref()]).ok()?;
    let sh = Arc::downgrade(s);
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let Some(s) = sh.upgrade() else { return Err(gst::FlowError::Flushing) };
                let Some(buf) = sample.buffer_owned() else { return Ok(gst::FlowSuccess::Ok) };
                let seg = sample.segment().and_then(|g| g.downcast_ref::<gst::ClockTime>().cloned());
                let Some(rt) = seg.and_then(|g| g.to_running_time(buf.pts())).map(|t| t.nseconds()) else { return Ok(gst::FlowSuccess::Ok) };
                let t = &s.tracks[i];
                let mut ring = t.ring.lock().unwrap();
                // As with frames; a little overlap between chunks is normal.
                if ring.back().is_some_and(|(last, _)| rt + 100_000_000 < *last) {
                    return Ok(gst::FlowSuccess::Ok);
                }
                if let Some(f) = t.rec.lock().unwrap().as_mut() {
                    f.push(rt, &buf);
                }
                ring.push_back((rt, buf));
                let cutoff = rt.saturating_sub(s.keep);
                while ring.front().is_some_and(|(t, _)| *t < cutoff) {
                    ring.pop_front();
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    Some(p)
}

/// (Re)start a track's capture if the process it follows changed or it failed.
fn check_track(s: &Arc<Shared>, i: usize) {
    let t = &s.tracks[i];
    let want: Vec<u32> = match &t.source {
        Source::Desktop { except } if except.len() > 1 => super::desktop_pids(except),
        Source::Desktop { except } => except.first().and_then(|a| super::app_root_pid(a)).into_iter().collect(),
        Source::App(app) => super::app_root_pid(app).into_iter().collect(),
        Source::Mic => vec![],
    };
    let mut pipe = t.pipeline.lock().unwrap();
    let err = pipe.as_ref().and_then(failed);
    if let Some(e) = &err {
        eprintln!("capture: track {i} ({:?}): {e}", t.source);
    }
    let mut pids = t.pids.lock().unwrap();
    // A program that isn't running, or a mix with nothing to mix, has no pipeline.
    let idle = want.is_empty() && (matches!(t.source, Source::App(_)) || mixes(&t.source));
    let missing = pipe.is_none() && !idle;
    if err.is_none() && *pids == want && !missing {
        return;
    }
    stop_pipeline(pipe.take());
    *pids = want;
    if let Some(p) = audio_pipeline(s, i, &pids) {
        if start(&p, s) {
            *pipe = Some(p);
        } else {
            stop_pipeline(Some(p));
        }
    }
}

fn watch(s: Arc<Shared>) {
    let mut next_video_try = Instant::now();
    while !s.stop.load(Ordering::Relaxed) {
        for i in 0..s.tracks.len() {
            check_track(&s, i);
        }
        // A track with nothing to capture (the app isn't running) stays silent in a recording, in step with the rest.
        let now = now_rt(&s).saturating_sub(300_000_000);
        for t in &s.tracks {
            if t.pipeline.lock().unwrap().is_none() {
                let _ring = t.ring.lock().unwrap();
                if let Some(f) = t.rec.lock().unwrap().as_mut() {
                    let to = f.sample_at(now);
                    f.silence_to(to);
                }
            }
        }
        // The screen capture stops on the secure desktop (UAC, lock screen) or a display change: restart it.
        let stalled = {
            let pipe = s.video_pipe.lock().unwrap();
            let err = pipe.as_ref().and_then(failed);
            if let Some(e) = &err {
                eprintln!("capture: video: {e}");
            }
            let quiet = s.video.lock().unwrap().last.is_some_and(|l| l.elapsed() > Duration::from_secs(4));
            pipe.is_none() || err.is_some() || quiet
        };
        if stalled && Instant::now() >= next_video_try && !s.stop.load(Ordering::Relaxed) {
            stop_pipeline(s.video_pipe.lock().unwrap().take());
            s.video.lock().unwrap().last = None;
            if start_video(&s).is_err() {
                next_video_try = Instant::now() + Duration::from_secs(5);
            }
        }
        let pause = Instant::now();
        for _ in 0..10 {
            if s.stop.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        // One second took far longer: the PC slept. Start every capture afresh.
        if pause.elapsed() > Duration::from_secs(15) {
            eprintln!("capture: restarting after sleep");
            stop_pipeline(s.video_pipe.lock().unwrap().take());
            s.video.lock().unwrap().last = None;
            for t in &s.tracks {
                stop_pipeline(t.pipeline.lock().unwrap().take());
            }
        }
    }
}

/// The best AAC encoder there is (Media Foundation's is always on Windows).
fn aac_encoder() -> Option<gst::Element> {
    for (name, props) in [("avenc_aac", vec![("bitrate", "160000".to_string())]), ("mfaacenc", vec![("bitrate", "160000".to_string())]), ("fdkaacenc", vec![("bitrate", "160000".to_string())])] {
        if let Some(e) = element(name, &props) {
            return Some(e);
        }
    }
    element("opusenc", &[("bitrate", "160000".into())])
}

/// An MP4 writer fed by app sources: one H.264 video source and one raw audio source per track.
fn mux_pipeline(out: &Path, caps: &gst::Caps, tracks: usize, live: bool) -> Result<(gst::Pipeline, gst_app::AppSrc, Vec<gst_app::AppSrc>), String> {
    let e = |f: &str| element(f, &[]).ok_or_else(|| format!("GStreamer element {f} is missing"));
    let p = gst::Pipeline::new();
    let mux = if live {
        // Written as fragments while it records (a crash keeps what was recorded), then finished as a normal MP4.
        element("mp4mux", &[("fragment-duration", "2000".into()), ("fragment-mode", "first-moov-then-finalise".into())]).ok_or("mp4mux is missing")?
    } else {
        element("mp4mux", &[("faststart", "true".into())]).ok_or("mp4mux is missing")?
    };
    let sink = e("filesink")?;
    sink.set_property("location", out.to_string_lossy().to_string());
    p.add_many([&mux, &sink]).map_err(|e| e.to_string())?;
    mux.link(&sink).map_err(|e| e.to_string())?;
    let vsrc = gst_app::AppSrc::builder().caps(caps).format(gst::Format::Time).is_live(live).build();
    vsrc.set_property("max-bytes", 0u64);
    p.add(&vsrc).map_err(|e| e.to_string())?;
    let link = |from: &gst::Element, kind: &str| -> Result<(), String> {
        let sink = mux.request_pad_simple(kind).ok_or_else(|| format!("mp4mux has no {kind} pad"))?;
        from.static_pad("src").ok_or("no src pad")?.link(&sink).map(|_| ()).map_err(|e| format!("{kind}: {e:?}"))
    };
    link(vsrc.upcast_ref(), "video_%u")?;
    let raw: gst::Caps = RAW_CAPS.parse().map_err(|_| "caps")?;
    let mut asrcs = vec![];
    for _ in 0..tracks {
        let a = gst_app::AppSrc::builder().caps(&raw).format(gst::Format::Time).is_live(live).build();
        a.set_property("max-bytes", 0u64);
        let conv = e("audioconvert")?;
        let enc = aac_encoder().ok_or("No audio encoder")?;
        let chain = [a.upcast_ref::<gst::Element>(), &conv, &enc];
        p.add_many(chain).map_err(|e| e.to_string())?;
        gst::Element::link_many(chain).map_err(|e| e.to_string())?;
        link(&enc, "audio_%u")?;
        asrcs.push(a);
    }
    Ok((p, vsrc, asrcs))
}

fn finish(p: &gst::Pipeline, timeout: Duration) -> Result<(), String> {
    let bus = p.bus().ok_or("no bus")?;
    let r = match bus.timed_pop_filtered(gst::ClockTime::from_nseconds(timeout.as_nanos() as u64), &[gst::MessageType::Eos, gst::MessageType::Error]) {
        Some(m) => match m.view() {
            gst::MessageView::Error(e) => Err(format!("{} ({})", e.error(), e.debug().unwrap_or_default())),
            _ => Ok(()),
        },
        None => Err("Writing the file took too long".into()),
    };
    let _ = p.set_state(gst::State::Null);
    r
}

impl Engine {
    /// Start capturing. Fails only if the screen can't be recorded at all.
    pub fn start(sources: Vec<Source>, seconds: u32, fps: u32, kbps: u32) -> Result<Engine, String> {
        let clock = gst::SystemClock::obtain();
        let base = clock.time();
        let shared = Arc::new(Shared {
            clock,
            base,
            keep: (seconds as u64 + 5) * 1_000_000_000,
            fps,
            kbps,
            encoder: Mutex::new(None),
            video: Mutex::new(VideoRing::default()),
            video_pipe: Mutex::new(None),
            tracks: sources.into_iter().map(|source| Track { source, ring: Mutex::default(), pipeline: Mutex::new(None), pids: Mutex::new(vec![]), rec: Mutex::new(None) }).collect(),
            recording: Mutex::new(None),
            stop: AtomicBool::new(false),
            video_error: Mutex::new(None),
            frames: AtomicU64::new(0),
            captured: AtomicU64::new(0),
        });
        for i in 0..shared.tracks.len() {
            check_track(&shared, i);
        }
        let first = start_video(&shared);
        let s = shared.clone();
        let watcher = std::thread::Builder::new().name("capture-watch".into()).spawn(move || watch(s)).ok();
        let engine = Engine { shared, watcher };
        first.map(|_| engine)
    }

    /// The encoder in use, for the status line.
    pub fn encoder(&self) -> Option<String> {
        self.shared.encoder.lock().unwrap().as_ref().map(|(n, _)| n.clone())
    }

    /// Write the last `seconds` to `out` (MP4, H.264 + AAC per track).
    /// Save the last `seconds` (or what there is); returns the clip's length in seconds.
    pub fn save(&self, out: &Path, seconds: u32) -> Result<f64, String> {
        let s = &self.shared;
        let (caps, frames) = {
            let v = s.video.lock().unwrap();
            let caps = v.caps.clone().ok_or_else(|| s.video_error.lock().unwrap().clone().unwrap_or_else(|| "Nothing recorded yet".into()))?;
            let Some(last) = v.packets.back() else { return Err("Nothing recorded yet".into()) };
            let want = last.rt.saturating_sub(seconds as u64 * 1_000_000_000);
            // Start on the last keyframe at or before the wanted start, so the clip is never short.
            let from = v.packets.iter().rposition(|p| p.key && p.rt <= want).or_else(|| v.packets.iter().position(|p| p.key)).ok_or("Nothing recorded yet")?;
            (caps, v.packets.iter().skip(from).map(|p| (p.rt, p.buf.clone())).collect::<Vec<_>>())
        };
        let t0 = frames[0].0;
        let frame = 1_000_000_000 / s.fps.max(1) as u64;
        let end = frames.last().unwrap().0 + frame;
        let audio: Vec<Vec<(u64, gst::Buffer)>> = s.tracks.iter().map(|t| t.ring.lock().unwrap().iter().filter(|(rt, _)| *rt + 100_000_000 >= t0 && *rt < end).cloned().collect()).collect();

        let (p, vsrc, asrcs) = mux_pipeline(out, &caps, audio.len(), false)?;
        p.set_state(gst::State::Playing).map_err(|e| e.to_string())?;
        for (rt, b) in &frames {
            let _ = vsrc.push_buffer(rebase(b, *rt, t0));
        }
        let _ = vsrc.end_of_stream();
        for (chunks, a) in audio.iter().zip(&asrcs) {
            let mut f = Feeder::new(a.clone(), t0);
            for (rt, b) in chunks {
                f.push(*rt, b);
            }
            let end_sample = f.sample_at(end);
            f.silence_to(end_sample);
            let _ = a.end_of_stream();
        }
        let r = finish(&p, Duration::from_secs(60 + seconds as u64));
        if r.is_err() {
            let _ = std::fs::remove_file(out);
        }
        r.map(|_| (end - t0) as f64 / 1e9)
    }

    pub fn is_recording(&self) -> bool {
        self.shared.recording.lock().unwrap().is_some()
    }

    /// Start a recording to `out`; it begins at the latest keyframe, so right away.
    pub fn start_recording(&self, out: &Path) -> Result<(), String> {
        let s = &self.shared;
        let v = s.video.lock().unwrap();
        let caps = v.caps.clone().ok_or_else(|| s.video_error.lock().unwrap().clone().unwrap_or_else(|| "Nothing recorded yet".into()))?;
        let Some(from) = v.packets.iter().rposition(|p| p.key) else { return Err("Nothing recorded yet".into()) };
        let t0 = v.packets[from].rt;
        let (p, vsrc, asrcs) = mux_pipeline(out, &caps, s.tracks.len(), true)?;
        p.set_state(gst::State::Playing).map_err(|e| e.to_string())?;
        for pk in v.packets.iter().skip(from) {
            let _ = vsrc.push_buffer(rebase(&pk.buf, pk.rt, t0));
        }
        for (t, a) in s.tracks.iter().zip(asrcs) {
            let ring = t.ring.lock().unwrap();
            let mut f = Feeder::new(a, t0);
            for (rt, b) in ring.iter().filter(|(rt, _)| *rt + 100_000_000 >= t0) {
                f.push(*rt, b);
            }
            *t.rec.lock().unwrap() = Some(f);
        }
        *s.recording.lock().unwrap() = Some(Recording { pipeline: p, video: vsrc, t0, out: out.to_path_buf() });
        drop(v);
        Ok(())
    }

    /// Finish the recording; returns its file.
    pub fn stop_recording(&self) -> Result<PathBuf, String> {
        let s = &self.shared;
        let rec = {
            let _v = s.video.lock().unwrap();
            s.recording.lock().unwrap().take()
        };
        let Some(rec) = rec else { return Err("Not recording".into()) };
        let end = now_rt(s);
        let _ = rec.video.end_of_stream();
        for t in &s.tracks {
            let _ring = t.ring.lock().unwrap();
            if let Some(mut f) = t.rec.lock().unwrap().take() {
                let end_sample = f.sample_at(end);
                f.silence_to(end_sample);
                let _ = f.src.end_of_stream();
            }
        }
        let _ = rec.t0;
        finish(&rec.pipeline, Duration::from_secs(120)).map(|_| rec.out)
    }

    /// Stop capturing (a running recording is finished first).
    pub fn stop(mut self) {
        if self.is_recording() {
            let _ = self.stop_recording();
        }
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(w) = self.watcher.take() {
            let _ = w.join();
        }
        stop_pipeline(self.shared.video_pipe.lock().unwrap().take());
        for t in &self.shared.tracks {
            stop_pipeline(t.pipeline.lock().unwrap().take());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A capture that restarts long after Instant Replay started (screen unlocked, another app makes
    /// sound) must carry on from now, not make up everything since the start.
    #[test]
    #[ignore = "needs Windows, a GPU and an app with sound open"]
    fn restart_after_hours() {
        gst::init().unwrap();
        std::env::set_var("CLIPS_TEST_SCREEN", "1");
        let uptime = std::env::var("CLIPS_TEST_UPTIME").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(30 * 60) * 1_000_000_000;
        // A clock of its own, set ahead, so the test does not depend on how long this PC has been on.
        let clock: gst::Clock = gst::glib::Object::new::<gst::SystemClock>().upcast();
        let base = clock.time();
        clock.set_calibration(base, base + gst::ClockTime::from_nseconds(uptime), 1, 1);
        let s = Arc::new(Shared {
            clock,
            base,
            keep: 20_000_000_000,
            // Low, so machines without a GPU (CI) keep up.
            fps: 30,
            kbps: 8000,
            encoder: Mutex::new(None),
            video: Mutex::default(),
            video_pipe: Mutex::new(None),
            tracks: vec![Track {
                source: Source::Desktop { except: vec!["Discord".into(), "Spotify".into()] },
                ring: Mutex::default(),
                pipeline: Mutex::new(None),
                pids: Mutex::default(),
                rec: Mutex::new(None),
            }],
            recording: Mutex::new(None),
            stop: AtomicBool::new(false),
            video_error: Mutex::new(None),
            frames: AtomicU64::new(0),
            captured: AtomicU64::new(0),
        });
        let began = now_rt(&s);
        // What was captured before the restart.
        s.video.lock().unwrap().packets.push_back(Packet { rt: began, buf: gst::Buffer::new(), key: true });
        s.tracks[0].ring.lock().unwrap().push_back((began, gst::Buffer::new()));
        check_track(&s, 0);
        println!("sound captured from {} programs", s.tracks[0].pids.lock().unwrap().len());
        println!("video: {:?}", start_video(&s));
        for _ in 0..std::env::var("CLIPS_TEST_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(8u32) {
            std::thread::sleep(Duration::from_secs(1));
            let a = s.tracks[0].ring.lock().unwrap();
            let old: Vec<u64> = a.iter().map(|(rt, _)| *rt / 1_000_000_000).filter(|t| *t < began / 1_000_000_000).collect();
            println!("sound: {} chunks, {} from before: {:?} to {:?} s of {}", a.len(), old.len(), old.iter().min(), old.iter().max(), began / 1_000_000_000);
        }
        stop_pipeline(s.video_pipe.lock().unwrap().take());
        stop_pipeline(s.tracks[0].pipeline.lock().unwrap().take());
        let secs = (now_rt(&s) - began) as f64 / 1e9;
        let v = s.video.lock().unwrap();
        let a = s.tracks[0].ring.lock().unwrap();
        let sound: usize = a.iter().map(|(_, b)| b.size()).sum();
        let (vold, aold) = (v.packets.iter().filter(|p| p.rt < began).count(), a.iter().filter(|(rt, _)| *rt < began).count());
        println!("{secs:.1} s: {} frames kept ({vold} from before), {} encoded; sound {} chunks ({aold} from before), {:.0} MB", v.packets.len(), s.frames.load(Ordering::Relaxed), a.len(), sound as f64 / 1e6);
        assert_eq!((vold, aold), (0, 0), "made-up frames or sound from before the restart");
        let last = v.packets.back().unwrap().rt;
        // Not how far it got: a CPU encoder on a busy machine runs behind.
        assert!(v.packets.len() > 10 && last > began, "the restarted capture doesn't record");
    }
}

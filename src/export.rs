//! Export: turn an edit (segments of one or more clips, plus an audio mix) into one file with ffmpeg.
//! `command` builds the ffmpeg arguments and is plain Rust so it can be unit-tested; `dialog` is the UI.

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

/// One input file.
#[derive(Clone, Debug)]
pub struct Source {
    pub path: PathBuf,
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    /// Number of audio streams.
    pub audio: usize,
    /// MP4 track ids of the audio streams, in order (to match GStreamer pads to tracks).
    pub audio_ids: Vec<u32>,
    /// The audio streams' title (else handler) tags, for naming tracks.
    pub audio_tags: Vec<String>,
}

/// A piece of a source, in source seconds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Segment {
    pub src: usize,
    pub start: f64,
    pub end: f64,
}

impl Segment {
    pub fn len(&self) -> f64 {
        self.end - self.start
    }
}

/// Mix setting of one audio track (track i = the i-th audio stream of every source).
#[derive(Clone, Debug)]
pub struct Track {
    pub name: String,
    pub volume: f64,
    pub muted: bool,
}

impl Track {
    pub fn audible(&self) -> bool {
        !self.muted && self.volume > 0.001
    }
}

pub struct Job {
    pub sources: Vec<Source>,
    pub segments: Vec<Segment>,
    pub tracks: Vec<Track>,
}

impl Job {
    pub fn duration(&self) -> f64 {
        self.segments.iter().map(Segment::len).sum()
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Format {
    Mp4H264,
    Mp4Hevc,
    Mp4Av1,
    WebmVp9,
    MkvH264,
    MovH264,
    Gif,
    Mp3,
    M4a,
    Wav,
}

pub const FORMATS: [(Format, &str, &str); 10] = [
    (Format::Mp4H264, "MP4 · H.264", "Plays everywhere: Discord, phones, browsers"),
    (Format::Mp4Hevc, "MP4 · HEVC", "About 40% smaller, newer players only"),
    (Format::Mp4Av1, "MP4 · AV1", "Smallest file, slow to export"),
    (Format::WebmVp9, "WebM · VP9", "Open format for the web"),
    (Format::MkvH264, "MKV · H.264", "Keeps separate audio tracks well"),
    (Format::MovH264, "MOV · H.264", "For Apple apps and editors"),
    (Format::Gif, "GIF", "Animated picture, no sound"),
    (Format::Mp3, "MP3", "Sound only"),
    (Format::M4a, "M4A · AAC", "Sound only"),
    (Format::Wav, "WAV", "Sound only, uncompressed"),
];

impl Format {
    pub fn ext(self) -> &'static str {
        match self {
            Format::Mp4H264 | Format::Mp4Hevc | Format::Mp4Av1 => "mp4",
            Format::WebmVp9 => "webm",
            Format::MkvH264 => "mkv",
            Format::MovH264 => "mov",
            Format::Gif => "gif",
            Format::Mp3 => "mp3",
            Format::M4a => "m4a",
            Format::Wav => "wav",
        }
    }
    pub fn has_video(self) -> bool {
        !matches!(self, Format::Mp3 | Format::M4a | Format::Wav)
    }
    pub fn has_audio(self) -> bool {
        self != Format::Gif
    }
    /// Containers that can hold several audio tracks.
    pub fn multi_audio(self) -> bool {
        matches!(self, Format::Mp4H264 | Format::Mp4Hevc | Format::Mp4Av1 | Format::MkvH264 | Format::MovH264 | Format::WebmVp9)
    }
    fn index(self) -> usize {
        FORMATS.iter().position(|f| f.0 == self).unwrap_or(0)
    }
}

pub const HEIGHTS: [(u32, &str); 7] = [(0, "Original"), (2160, "2160p (4K)"), (1440, "1440p"), (1080, "1080p"), (720, "720p"), (480, "480p"), (360, "360p")];
pub const RATES: [(u32, &str); 6] = [(0, "Original"), (120, "120 fps"), (60, "60 fps"), (30, "30 fps"), (24, "24 fps"), (15, "15 fps")];
pub const QUALITIES: [&str; 5] = ["Best", "High", "Medium", "Low", "Custom"];
/// The quality choice that uses `Settings::crf`.
pub const CUSTOM_QUALITY: usize = 4;
pub const SPEEDS: [&str; 3] = ["Fast", "Balanced", "Smallest File"];
pub const AUDIO_MODES: [&str; 3] = ["Mix Into One Track", "Keep Tracks Separate", "No Sound"];
pub const AUDIO_KBPS: [u32; 6] = [96, 128, 160, 192, 256, 320];

/// Export choices; remembered between exports.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub format: usize,
    pub height: u32,
    pub fps: u32,
    pub quality: usize,
    pub speed: usize,
    /// Aim for a file size instead of a quality.
    pub limit_size: bool,
    pub target_mb: f64,
    pub audio_mode: usize,
    pub audio_kbps: u32,
    pub normalize: bool,
    /// Loudness target for `normalize`, LUFS.
    pub lufs: f64,
    pub fade: bool,
    /// Fade length in seconds.
    pub fade_secs: f64,
    /// Custom quality: CRF on the H.264 scale (lower is better), shifted per codec like the presets.
    pub crf: u32,
    pub gpu: bool,
    pub dir: Option<PathBuf>,
    /// Editor: height of the audio part under the timeline; None fits it.
    pub panel_height: Option<i32>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            format: 0,
            height: 0,
            fps: 0,
            quality: 1,
            speed: 1,
            limit_size: false,
            target_mb: 10.0,
            audio_mode: 0,
            audio_kbps: 192,
            normalize: false,
            lufs: -16.0,
            fade: false,
            fade_secs: 0.5,
            crf: 21,
            gpu: false,
            dir: None,
            panel_height: None,
        }
    }
}

impl Settings {
    pub fn format(&self) -> Format {
        FORMATS.get(self.format).map_or(Format::Mp4H264, |f| f.0)
    }
}

/// Output frame size: the chosen height (never upscaled past 4K), width from the first clip's shape, both even.
pub fn out_size(s: &Settings, job: &Job) -> (u32, u32) {
    let first = job.segments.first().and_then(|g| job.sources.get(g.src));
    let (w, h) = first.map_or((1920, 1080), |s| (s.width.max(2), s.height.max(2)));
    let even = |v: f64| ((v / 2.0).round() as u32 * 2).max(2);
    let target = match (s.height, s.format()) {
        (0, Format::Gif) => h.min(480),
        (0, _) => h,
        (t, _) => t,
    };
    (even(w as f64 * target as f64 / h as f64), even(target as f64))
}

pub fn out_fps(s: &Settings, job: &Job) -> f64 {
    let src = job.segments.first().and_then(|g| job.sources.get(g.src)).map_or(60.0, |s| s.fps);
    match (s.fps, s.format()) {
        (0, Format::Gif) => src.min(15.0),
        (0, _) => src,
        (f, _) => f as f64,
    }
}

/// Audio tracks that end up in the file.
fn audio_out(s: &Settings, job: &Job) -> usize {
    let f = s.format();
    let audible = job.tracks.iter().filter(|t| t.audible()).count();
    if !f.has_audio() || s.audio_mode == 2 || audible == 0 {
        0
    } else if s.audio_mode == 1 && f.multi_audio() {
        audible
    } else {
        1
    }
}

/// Video bitrate (kbit/s) that lands the file on `target_mb`, after the sound.
pub fn target_kbps(s: &Settings, job: &Job) -> f64 {
    let dur = job.duration().max(0.1);
    let total = s.target_mb * 8000.0 * 0.96; // kbit, minus ~4% container overhead
    let audio = audio_out(s, job) as f64 * s.audio_kbps as f64 * dur;
    ((total - audio) / dur).max(50.0)
}

/// Rough size in MB, for the estimate in the dialog.
pub fn estimate_mb(s: &Settings, job: &Job) -> f64 {
    let dur = job.duration();
    let f = s.format();
    let audio = audio_out(s, job) as f64 * s.audio_kbps as f64;
    let audio = if f == Format::Wav { 1536.0 * audio_out(s, job).max(1) as f64 } else { audio };
    if !f.has_video() {
        return audio * dur / 8000.0;
    }
    if s.limit_size && f != Format::Gif {
        return s.target_mb;
    }
    let (w, h) = out_size(s, job);
    let px = w as f64 * h as f64 * out_fps(s, job);
    // Bits per pixel of typical game footage for H.264 (0.11 at CRF 17, halving every 6); other codecs need less.
    let bpp = if f == Format::Gif { 0.065 } else { 0.11 * 2f64.powf((17.0 - base_crf(s) as f64) / 6.0) };
    let codec = match f {
        Format::Mp4Hevc => 0.6,
        Format::Mp4Av1 => 0.5,
        Format::WebmVp9 => 0.65,
        Format::Gif => 4.0,
        _ => 1.0,
    };
    (px * bpp * codec / 1000.0 + audio) * dur / 8000.0
}

/// CRF on the H.264 scale for the chosen quality.
fn base_crf(s: &Settings) -> u32 {
    match s.quality {
        CUSTOM_QUALITY => s.crf.min(51),
        q => [17, 21, 25, 29][q.min(3)],
    }
}

fn crf(s: &Settings) -> u32 {
    let base = base_crf(s);
    match s.format() {
        Format::Mp4Hevc => base + 3,
        Format::Mp4Av1 => base + 10,
        Format::WebmVp9 => base + 12,
        _ => base,
    }
}

fn audio_codec(f: Format, kbps: u32) -> Vec<String> {
    let b = format!("{kbps}k");
    match f {
        Format::WebmVp9 => vec!["-c:a".into(), "libopus".into(), "-b:a".into(), b],
        Format::Mp3 => vec!["-c:a".into(), "libmp3lame".into(), "-b:a".into(), b],
        Format::Wav => vec!["-c:a".into(), "pcm_s16le".into()],
        _ => vec!["-c:a".into(), "aac".into(), "-b:a".into(), b],
    }
}

/// Video encoder arguments. `pass` is 0 for one pass, 1 or 2 for a two-pass size-limited export.
fn video_codec(s: &Settings, job: &Job, pass: u8, log: &Path) -> Vec<String> {
    let f = s.format();
    let speed = s.speed.min(2);
    // One-pass encoders overshoot a little; aim lower so the file stays under the limit.
    let margin = if two_pass(s) { 1.0 } else { 0.9 };
    let kbps = (target_kbps(s, job) * margin).round() as u64;
    let limit = s.limit_size;
    let mut a: Vec<String> = Vec::new();
    let mut push = |v: &[&str]| a.extend(v.iter().map(|s| s.to_string()));
    let log = log.display().to_string();
    match f {
        Format::Gif => {}
        _ if s.gpu && matches!(f, Format::Mp4H264 | Format::MkvH264 | Format::MovH264 | Format::Mp4Hevc | Format::Mp4Av1) => {
            let enc = match f {
                Format::Mp4Hevc => "hevc_nvenc",
                Format::Mp4Av1 => "av1_nvenc",
                _ => "h264_nvenc",
            };
            push(&["-c:v", enc, "-preset", ["p3", "p5", "p7"][speed]]);
            if limit {
                push(&["-rc", "vbr", "-b:v", &format!("{kbps}k"), "-maxrate", &format!("{}k", kbps * 3 / 2), "-bufsize", &format!("{}k", kbps * 2)]);
            } else {
                push(&["-rc", "vbr", "-cq", &(crf(s) + 2).to_string(), "-b:v", "0"]);
            }
            if f == Format::Mp4Hevc {
                push(&["-tag:v", "hvc1"]);
            }
        }
        Format::Mp4Hevc => {
            push(&["-c:v", "libx265", "-preset", ["veryfast", "medium", "slow"][speed], "-tag:v", "hvc1"]);
            if limit {
                push(&["-b:v", &format!("{kbps}k"), "-x265-params", &format!("pass={pass}:stats={log}.x265:log-level=error")]);
            } else {
                push(&["-crf", &crf(s).to_string(), "-x265-params", "log-level=error"]);
            }
        }
        Format::Mp4Av1 => {
            push(&["-c:v", "libsvtav1", "-preset", ["10", "7", "5"][speed]]);
            if limit {
                push(&["-b:v", &format!("{kbps}k")]);
            } else {
                push(&["-crf", &crf(s).to_string()]);
            }
        }
        Format::WebmVp9 => {
            push(&["-c:v", "libvpx-vp9", "-row-mt", "1", "-deadline", "good", "-cpu-used", ["5", "3", "1"][speed]]);
            if limit {
                push(&["-b:v", &format!("{kbps}k"), "-pass", &pass.max(1).to_string(), "-passlogfile", &log]);
            } else {
                push(&["-crf", &crf(s).to_string(), "-b:v", "0"]);
            }
        }
        _ => {
            push(&["-c:v", "libx264", "-preset", ["veryfast", "medium", "slow"][speed]]);
            if limit {
                push(&["-b:v", &format!("{kbps}k"), "-pass", &pass.max(1).to_string(), "-passlogfile", &log]);
            } else {
                push(&["-crf", &crf(s).to_string()]);
            }
        }
    }
    if f != Format::Gif {
        push(&["-pix_fmt", "yuv420p"]);
    }
    a
}

/// Does a size-limited export of this format need two passes?
fn two_pass(s: &Settings) -> bool {
    s.limit_size && !s.gpu && matches!(s.format(), Format::Mp4H264 | Format::MkvH264 | Format::MovH264 | Format::Mp4Hevc | Format::WebmVp9)
}

/// The filter graph: cut every segment, mix its audio, then join them all.
fn filter_graph(s: &Settings, job: &Job) -> (String, bool, usize) {
    let f = s.format();
    let (w, h) = out_size(s, job);
    let fps = out_fps(s, job);
    let n_audio = audio_out(s, job);
    let audible: Vec<(usize, &Track)> = job.tracks.iter().enumerate().filter(|(_, t)| t.audible()).collect();
    let mut g = String::new();
    let mut concat_in = String::new();
    for (k, seg) in job.segments.iter().enumerate() {
        let src = &job.sources[seg.src];
        let (a, b) = (seg.start, seg.end);
        if f.has_video() {
            g += &format!(
                "[{i}:v:0]trim=start={a:.4}:end={b:.4},setpts=PTS-STARTPTS,scale={w}:{h}:force_original_aspect_ratio=decrease:flags=lanczos,\
                 pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps={fps},format=yuv420p[v{k}];",
                i = seg.src
            );
            concat_in += &format!("[v{k}]");
        }
        if n_audio == 0 {
            continue;
        }
        let mut parts = Vec::new();
        for (t, track) in &audible {
            let label = format!("a{k}_{t}");
            if *t < src.audio {
                g += &format!(
                    "[{i}:a:{t}]atrim=start={a:.4}:end={b:.4},asetpts=PTS-STARTPTS,aresample=48000,aformat=channel_layouts=stereo,volume={v:.3}[{label}];",
                    i = seg.src,
                    v = track.volume
                );
            } else {
                g += &format!("anullsrc=r=48000:cl=stereo,atrim=duration={:.4}[{label}];", seg.len());
            }
            parts.push(label);
        }
        if n_audio == 1 && parts.len() > 1 {
            g += &format!("{}amix=inputs={}:normalize=0:duration=first[a{k}];", parts.iter().map(|p| format!("[{p}]")).collect::<String>(), parts.len());
            concat_in += &format!("[a{k}]");
        } else {
            concat_in += &parts.iter().map(|p| format!("[{p}]")).collect::<String>();
        }
    }
    let n = job.segments.len();
    let v = if f.has_video() { 1 } else { 0 };
    let outs: String = (if v == 1 { "[vc]".to_string() } else { String::new() }) + &(0..n_audio).map(|i| format!("[ac{i}]")).collect::<String>();
    g += &format!("{concat_in}concat=n={n}:v={v}:a={n_audio}{outs};");
    let total = job.duration();
    // Finishing touches on the joined result.
    if v == 1 {
        let mut chain = vec![];
        if let Some(d) = fade(s, total) {
            chain.push(format!("fade=t=in:st=0:d={d:.3},fade=t=out:st={:.3}:d={d:.3}", total - d));
        }
        if f == Format::Gif {
            chain.push("split[g1][g2];[g1]palettegen=stats_mode=diff[pal];[g2][pal]paletteuse=dither=bayer:bayer_scale=4".into());
        }
        if chain.is_empty() {
            g += "[vc]null[vout];";
        } else {
            g += &format!("[vc]{}[vout];", chain.join(","));
        }
    }
    for i in 0..n_audio {
        let mut chain = vec![];
        if s.normalize {
            chain.push(format!("loudnorm=I={:.1}:TP=-1.5:LRA=11", s.lufs.clamp(-70.0, -5.0)));
        }
        if let Some(d) = fade(s, total) {
            chain.push(format!("afade=t=in:st=0:d={d:.3},afade=t=out:st={:.3}:d={d:.3}", total - d));
        }
        chain.push("aresample=48000".into());
        g += &format!("[ac{i}]{}[aout{i}];", chain.join(","));
    }
    g.pop();
    (g, v == 1, n_audio)
}

/// Fade length, if the export fades: never more than a third of it.
fn fade(s: &Settings, total: f64) -> Option<f64> {
    (s.fade && total > 0.3).then(|| s.fade_secs.clamp(0.05, total / 3.0))
}

/// Full ffmpeg argument lists (one per pass) for exporting `job` to `out`.
pub fn command(s: &Settings, job: &Job, out: &Path, log: &Path) -> Vec<Vec<String>> {
    let f = s.format();
    let base = |s: &Settings| -> (Vec<String>, bool, usize) {
        let (graph, video, n_audio) = filter_graph(s, job);
        let mut a: Vec<String> = ["-hide_banner", "-nostdin", "-y", "-v", "error", "-progress", "pipe:1", "-nostats"].iter().map(|s| s.to_string()).collect();
        for src in &job.sources {
            a.push("-i".into());
            a.push(src.path.display().to_string());
        }
        a.push("-filter_complex".into());
        a.push(graph);
        if video {
            a.extend(["-map".into(), "[vout]".into()]);
        }
        (a, video, n_audio)
    };
    let finish = |mut a: Vec<String>| {
        if matches!(f, Format::Mp4H264 | Format::Mp4Hevc | Format::Mp4Av1 | Format::MovH264 | Format::M4a) {
            a.extend(["-movflags".into(), "+faststart".into()]);
        }
        if f == Format::Gif {
            a.extend(["-loop".into(), "0".into()]);
        }
        a
    };
    let pass = if two_pass(s) { 2 } else { 0 };
    let (mut a, _, n_audio) = base(s);
    a.extend(video_codec(s, job, pass, log));
    let names: Vec<&Track> = job.tracks.iter().filter(|t| t.audible()).collect();
    for i in 0..n_audio {
        a.extend(["-map".to_string(), format!("[aout{i}]")]);
        // Name the tracks so players and editors show them.
        let name = if n_audio == 1 { "Mix".to_string() } else { names.get(i).map_or(format!("Track {}", i + 1), |t| t.name.clone()) };
        a.extend([format!("-metadata:s:a:{i}"), format!("title={name}")]);
    }
    if n_audio > 0 {
        a.extend(audio_codec(f, s.audio_kbps));
    }
    let mut a = finish(a);
    a.push(out.display().to_string());
    if pass == 0 {
        return vec![a];
    }
    // First pass: video only, same bitrate, thrown away.
    let silent = Settings { audio_mode: 2, ..s.clone() };
    let (mut p1, _, _) = base(&silent);
    p1.extend(video_codec(s, job, 1, log));
    p1.extend(["-an".into(), "-f".into(), "null".into(), crate::platform::NULL_FILE.into()]);
    vec![p1, a]
}

/// Probe a file for the editor: duration, frame size and rate, audio streams.
pub fn probe(path: &Path) -> Option<Source> {
    let out = crate::platform::tool("ffprobe")
        .args(["-v", "error", "-show_entries", "stream=codec_type,width,height,avg_frame_rate,id:stream_tags=title,handler_name:format=duration", "-of", "json"])
        .arg(path)
        .output()
        .ok()?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let duration = v["format"]["duration"].as_str()?.parse::<f64>().ok()?;
    let streams = v["streams"].as_array()?;
    let video = streams.iter().find(|s| s["codec_type"] == "video");
    let rate = video.and_then(|s| s["avg_frame_rate"].as_str()).and_then(|r| {
        let (a, b) = r.split_once('/')?;
        let (a, b) = (a.parse::<f64>().ok()?, b.parse::<f64>().ok()?);
        (b > 0.0 && a > 0.0).then(|| a / b)
    });
    let audio: Vec<&serde_json::Value> = streams.iter().filter(|s| s["codec_type"] == "audio").collect();
    Some(Source {
        path: path.to_path_buf(),
        duration,
        width: video.and_then(|s| s["width"].as_u64()).unwrap_or(0) as u32,
        height: video.and_then(|s| s["height"].as_u64()).unwrap_or(0) as u32,
        fps: rate.unwrap_or(60.0).min(240.0),
        audio: audio.len(),
        audio_ids: audio.iter().filter_map(|s| s["id"].as_str().and_then(|i| u32::from_str_radix(i.trim_start_matches("0x"), 16).ok())).collect(),
        audio_tags: audio
            .iter()
            .map(|s| ["title", "handler_name"].iter().find_map(|k| s["tags"][k].as_str().filter(|t| !t.trim().is_empty())).unwrap_or_default().to_string())
            .collect(),
    })
}

/// Is the NVIDIA encoder usable with this ffmpeg and driver? Checked once per run.
pub fn gpu_available() -> bool {
    static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OK.get_or_init(|| {
        crate::platform::tool("ffmpeg")
            .args(["-hide_banner", "-v", "error", "-f", "lavfi", "-i", "color=black:s=256x256:r=30", "-t", "0.2", "-c:v", "h264_nvenc", "-f", "null", "-"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

// ---------------------------------------------------------------------------------------------
// Drag and drop

/// Let `widget` be dragged into other apps (Discord, a chat, Files) as the file `path()`.
pub fn add_file_drag(widget: &impl IsA<gtk::Widget>, path: impl Fn() -> Option<PathBuf> + 'static) {
    add_file_drag_with_icon(widget, path, || None);
}

/// Like `add_file_drag`, with a picture for the drag icon (else a picture of the widget).
pub fn add_file_drag_with_icon(widget: &impl IsA<gtk::Widget>, path: impl Fn() -> Option<PathBuf> + 'static, picture: impl Fn() -> Option<gdk::Texture> + 'static) {
    let drag = gtk::DragSource::new();
    drag.set_actions(gdk::DragAction::COPY);
    // GTK can't give a file to other apps on Windows; the shell drags it there (with its own picture).
    #[cfg(windows)]
    drag.connect_prepare(move |d, _, _| {
        let _ = &picture;
        let d = d.downgrade();
        // Afterwards GTK's own gesture starts over, so the next click is a click.
        crate::platform::drag_file(path()?, move || d.upgrade().iter().for_each(|d| d.reset()));
        None
    });
    #[cfg(not(windows))]
    let w = widget.as_ref().clone();
    #[cfg(not(windows))]
    drag.connect_prepare(move |d, _, _| {
        let p = path()?;
        // The drag icon: at most 240 px wide (the player's video is huge).
        let (pw, ph) = match picture() {
            Some(ref t) => (t.width() as f32, t.height() as f32),
            None => (w.width() as f32, w.height() as f32),
        };
        let k = (240.0 / pw.max(1.0)).min(1.0);
        let (iw, ih) = (pw * k, ph * k);
        let snap = gtk::Snapshot::new();
        match picture() {
            Some(t) => snap.append_texture(&t, &gtk::graphene::Rect::new(0.0, 0.0, iw, ih)),
            None => {
                snap.scale(k, k);
                gtk::WidgetPaintable::new(Some(&w)).snapshot(&snap, pw as f64, ph as f64);
            }
        }
        if let Some(icon) = snap.to_paintable(Some(&gtk::graphene::Size::new(iw, ih))) {
            d.set_icon(Some(&icon), (iw / 2.0) as i32, (ih / 2.0) as i32);
        }
        let list = gdk::FileList::from_array(&[gio::File::for_path(&p)]);
        Some(gdk::ContentProvider::for_value(&list.to_value()))
    });
    widget.add_controller(drag);
}

/// A card for a finished file: drag it anywhere, or open its folder.
/// A number row with quick picks beside it; any value in range can be typed.
pub fn spin_row(title: &str, value: f64, range: (f64, f64), step: f64, digits: u32, picks: &[(f64, &str)]) -> adw::SpinRow {
    let row = adw::SpinRow::builder()
        .title(title)
        .adjustment(&gtk::Adjustment::new(value.clamp(range.0, range.1), range.0, range.1, step, step * 10.0, 0.0))
        .digits(digits)
        .numeric(true)
        .build();
    if picks.is_empty() {
        return row;
    }
    let chips = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    chips.set_valign(gtk::Align::Center);
    chips.set_halign(gtk::Align::End);
    chips.set_margin_end(6);
    for (v, label) in picks {
        let b = gtk::Button::builder().label(*label).css_classes(["flat", "pill-small"]).build();
        let (r, v) = (row.clone(), *v);
        b.connect_clicked(move |_| r.set_value(v));
        chips.append(&b);
    }
    row.add_suffix(&chips);
    // Picks left of the number, so the numbers line up at the right edge in every row.
    fn find_spin(w: &gtk::Widget) -> Option<gtk::Widget> {
        if w.is::<gtk::SpinButton>() {
            return Some(w.clone());
        }
        let mut c = w.first_child();
        while let Some(child) = c {
            if let Some(s) = find_spin(&child) {
                return Some(s);
            }
            c = child.next_sibling();
        }
        None
    }
    if let Some(spin) = find_spin(row.upcast_ref()) {
        let mut w: gtk::Widget = chips.upcast();
        while let Some(p) = w.parent() {
            if Some(&p) == spin.parent().as_ref() {
                w.set_halign(gtk::Align::End);
                w.set_hexpand(true);
                spin.set_hexpand(false);
                w.insert_before(&p, Some(&spin));
                break;
            }
            w = p;
        }
    }
    row
}

/// Index of `v` in a preset list, or the "Custom" entry after the presets.
fn preset_or_custom(values: impl Iterator<Item = u32>, v: u32) -> usize {
    let values: Vec<u32> = values.collect();
    values.iter().position(|x| *x == v).unwrap_or(values.len())
}

pub fn file_chip(path: &Path) -> gtk::Widget {
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    b.add_css_class("file-chip");
    let icon = gtk::Image::from_gicon(&gio::content_type_get_icon(&gio::content_type_guess(Some(path), None).0));
    icon.set_pixel_size(40);
    b.append(&icon);
    let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
    text.set_valign(gtk::Align::Center);
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    text.append(&gtk::Label::builder().label(&name).xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::Middle).css_classes(["heading"]).build());
    let size = std::fs::metadata(path).map(|m| crate::clip::format_size(m.len())).unwrap_or_default();
    text.append(&gtk::Label::builder().label(format!("{size} · Drag me into Discord, a chat or a folder")).xalign(0.0).css_classes(["dim-label", "caption"]).build());
    b.append(&text);
    b.set_cursor_from_name(Some("grab"));
    let p = path.to_path_buf();
    add_file_drag(&b, move || Some(p.clone()));
    b.upcast()
}

// ---------------------------------------------------------------------------------------------
// Running ffmpeg

enum Progress {
    Fraction(f64),
    Done(Result<(), String>),
}

/// Run the passes on a thread; progress goes to `tx`. `child` lets the UI cancel.
fn run(passes: Vec<Vec<String>>, total: f64, child: Arc<Mutex<Option<Child>>>, tx: async_channel::Sender<Progress>) {
    std::thread::spawn(move || {
        let n = passes.len() as f64;
        for (i, args) in passes.iter().enumerate() {
            let spawned = crate::platform::tool_low("ffmpeg").args(args).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
            let mut c = match spawned {
                Ok(c) => c,
                Err(e) => {
                    let _ = tx.send_blocking(Progress::Done(Err(format!("Couldn't start ffmpeg: {e}"))));
                    return;
                }
            };
            let stdout = c.stdout.take();
            let mut stderr = c.stderr.take();
            *child.lock().unwrap() = Some(c);
            let err_thread = std::thread::spawn(move || {
                let mut s = String::new();
                if let Some(e) = stderr.as_mut() {
                    let _ = e.read_to_string(&mut s);
                }
                s
            });
            if let Some(out) = stdout {
                for line in BufReader::new(out).lines().map_while(Result::ok) {
                    if let Some(us) = line.strip_prefix("out_time_us=").and_then(|v| v.parse::<f64>().ok()) {
                        let f = ((us / 1e6) / total.max(0.1)).clamp(0.0, 1.0);
                        let _ = tx.send_blocking(Progress::Fraction((i as f64 + f) / n));
                    }
                }
            }
            let status = child.lock().unwrap().take().map(|mut c| c.wait());
            let err = err_thread.join().unwrap_or_default();
            match status {
                Some(Ok(s)) if s.success() => {}
                // Taken by cancel.
                None => {
                    let _ = tx.send_blocking(Progress::Done(Err("cancelled".into())));
                    return;
                }
                _ => {
                    let msg = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("ffmpeg failed").to_string();
                    let _ = tx.send_blocking(Progress::Done(Err(msg)));
                    return;
                }
            }
        }
        let _ = tx.send_blocking(Progress::Done(Ok(())));
    });
}

// ---------------------------------------------------------------------------------------------
// Dialog

/// The export dialog. `settings` is read and written back (remembered); `done` gets the new file.
pub fn dialog(parent: &impl IsA<gtk::Widget>, job: Job, name: String, settings: Rc<RefCell<Settings>>, save: Rc<dyn Fn()>, done: Rc<dyn Fn(PathBuf)>) {
    let job = Rc::new(job);
    let dialog = adw::Dialog::builder().title("Export").content_width(560).content_height(760).build();
    // Headless screenshots of the whole form.
    if let Some(h) = std::env::var("CLIPS_DIALOG_HEIGHT").ok().and_then(|h| h.parse().ok()) {
        dialog.set_content_height(h);
    }
    let s0 = settings.borrow().clone();

    let page = adw::PreferencesPage::new();
    let combo = |title: &str, items: &[&str], sel: usize| adw::ComboRow::builder().title(title).model(&gtk::StringList::new(items)).selected(sel as u32).build();

    // Format
    let fmt_group = adw::PreferencesGroup::builder().title("Format").build();
    let format_row = combo("Format", &FORMATS.iter().map(|f| f.1).collect::<Vec<_>>(), s0.format().index());
    format_row.set_subtitle(FORMATS[s0.format().index()].2);
    fmt_group.add(&format_row);
    page.add(&fmt_group);

    // Video
    let video_group = adw::PreferencesGroup::builder().title("Video").build();
    let src = job.segments.first().map(|g| &job.sources[g.src]);
    let orig = src.map_or("Original".to_string(), |s| format!("Original ({}×{})", s.width, s.height));
    let mut heights: Vec<String> = HEIGHTS.iter().map(|h| h.1.to_string()).collect();
    heights[0] = orig;
    heights.push("Custom".into());
    let height_row = combo("Resolution", &heights.iter().map(String::as_str).collect::<Vec<_>>(), preset_or_custom(HEIGHTS.iter().map(|h| h.0), s0.height));
    let custom_h = if s0.height == 0 { src.map_or(1080, |s| s.height) } else { s0.height };
    let height_spin = spin_row("Height in Pixels", custom_h as f64, (64.0, 4320.0), 2.0, 0, &[]);
    height_spin.set_subtitle("The width follows the clip's shape");
    let mut rates: Vec<String> = RATES.iter().map(|r| r.1.to_string()).collect();
    rates[0] = src.map_or("Original".into(), |s| format!("Original ({:.0} fps)", s.fps));
    rates.push("Custom".into());
    let fps_row = combo("Frame Rate", &rates.iter().map(String::as_str).collect::<Vec<_>>(), preset_or_custom(RATES.iter().map(|r| r.0), s0.fps));
    let custom_fps = if s0.fps == 0 { src.map_or(60.0, |s| s.fps.round()) } else { s0.fps as f64 };
    let fps_spin = spin_row("Frames per Second", custom_fps, (1.0, 240.0), 1.0, 0, &[]);
    let speed_row = combo("Encoding", &SPEEDS, s0.speed.min(2));
    speed_row.set_subtitle("Slower encoding makes smaller files at the same quality");
    let gpu_row = adw::SwitchRow::builder().title("Use the Graphics Card").subtitle("Much faster export with NVIDIA NVENC").active(s0.gpu).build();
    gpu_row.set_visible(false);
    video_group.add(&height_row);
    video_group.add(&height_spin);
    video_group.add(&fps_row);
    video_group.add(&fps_spin);
    video_group.add(&speed_row);
    video_group.add(&gpu_row);
    page.add(&video_group);
    // Probing the encoder takes a moment; show the switch only when it works.
    let (gtx, grx) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let _ = gtx.send_blocking(gpu_available());
    });
    let g = gpu_row.clone();
    glib::spawn_future_local(async move {
        if let Ok(ok) = grx.recv().await {
            g.set_visible(ok);
            if !ok {
                g.set_active(false);
            }
        }
    });

    // Size
    let size_group = adw::PreferencesGroup::builder().title("Size and Quality").build();
    let limit_row = adw::SwitchRow::builder().title("Limit File Size").subtitle("Aim for a size, for example 10 MB for Discord").active(s0.limit_size).build();
    let target_row = adw::SpinRow::builder()
        .title("Target Size (MB)")
        .adjustment(&gtk::Adjustment::new(s0.target_mb, 1.0, 4000.0, 1.0, 10.0, 0.0))
        .digits(0)
        .build();
    let presets = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    presets.set_valign(gtk::Align::Center);
    for mb in [10.0, 25.0, 50.0, 100.0] {
        let b = gtk::Button::builder().label(format!("{mb:.0}")).css_classes(["flat", "pill-small"]).tooltip_text(format!("{mb:.0} MB")).build();
        let t = target_row.clone();
        b.connect_clicked(move |_| t.set_value(mb));
        presets.append(&b);
    }
    target_row.add_prefix(&presets);
    let quality_row = combo("Quality", &QUALITIES, s0.quality.min(CUSTOM_QUALITY));
    let crf_spin = spin_row("Quality Level (CRF)", s0.crf as f64, (0.0, 51.0), 1.0, 0, &[]);
    crf_spin.set_subtitle("Lower is sharper and bigger. Best is 17, Low 29");
    size_group.add(&limit_row);
    size_group.add(&target_row);
    size_group.add(&quality_row);
    size_group.add(&crf_spin);
    page.add(&size_group);

    // Audio
    let audio_group = adw::PreferencesGroup::builder().title("Sound").build();
    let audible = job.tracks.iter().filter(|t| t.audible()).count();
    let mode_row = combo("Audio Tracks", &AUDIO_MODES, s0.audio_mode.min(2));
    mode_row.set_subtitle(&format!("{audible} of {} tracks are on in the mixer", job.tracks.len()));
    let kbps_labels: Vec<String> = AUDIO_KBPS.iter().map(|k| format!("{k} kbit/s")).chain(["Custom".to_string()]).collect();
    let kbps_row = combo("Audio Quality", &kbps_labels.iter().map(String::as_str).collect::<Vec<_>>(), preset_or_custom(AUDIO_KBPS.into_iter(), s0.audio_kbps));
    let kbps_spin = spin_row("Audio Bitrate (kbit/s)", s0.audio_kbps as f64, (16.0, 512.0), 8.0, 0, &[]);
    let norm_row = adw::SwitchRow::builder().title("Even Out Loudness").subtitle("Normalize every clip to the same loudness").active(s0.normalize).build();
    let lufs_spin = spin_row("Target Loudness (LUFS)", s0.lufs, (-40.0, -5.0), 1.0, 0, &[(-14.0, "−14"), (-16.0, "−16"), (-23.0, "−23")]);
    lufs_spin.set_subtitle("YouTube and Spotify use −14, podcasts −16, TV −23");
    audio_group.add(&mode_row);
    audio_group.add(&kbps_row);
    audio_group.add(&kbps_spin);
    audio_group.add(&norm_row);
    audio_group.add(&lufs_spin);
    page.add(&audio_group);

    let extra = adw::PreferencesGroup::builder().title("Finish").build();
    let fade_row = adw::SwitchRow::builder().title("Fade In and Out").subtitle("From black and silence at the start, to them at the end").active(s0.fade).build();
    let fade_spin = spin_row("Fade Length (seconds)", s0.fade_secs, (0.1, 10.0), 0.1, 1, &[(0.5, "0.5"), (1.0, "1"), (2.0, "2")]);
    extra.add(&fade_row);
    extra.add(&fade_spin);
    page.add(&extra);

    // Save
    let save_group = adw::PreferencesGroup::builder().title("Save").build();
    let name_row = adw::EntryRow::builder().title("File Name").text(&name).build();
    let dir = s0.dir.clone().unwrap_or_else(|| crate::platform::videos_dir().join("Clips").join("Exports"));
    let dir = Rc::new(RefCell::new(dir));
    let dir_row = adw::ActionRow::builder().title("Folder").subtitle(dir.borrow().display().to_string()).build();
    let change = gtk::Button::builder().label("Change…").valign(gtk::Align::Center).build();
    dir_row.add_suffix(&change);
    save_group.add(&name_row);
    save_group.add(&dir_row);
    page.add(&save_group);

    // Footer: estimate + export button
    let estimate = gtk::Label::builder().xalign(0.0).hexpand(true).css_classes(["dim-label", "numeric"]).build();
    let export_btn = gtk::Button::builder().label("Export").css_classes(["suggested-action", "pill"]).build();
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    footer.add_css_class("export-footer");
    footer.append(&estimate);
    footer.append(&export_btn);

    // Progress and result views
    let progress = gtk::ProgressBar::builder().show_text(false).build();
    let progress_label = gtk::Label::builder().css_classes(["dim-label", "numeric"]).build();
    let cancel_btn = gtk::Button::builder().label("Cancel").halign(gtk::Align::Center).css_classes(["pill"]).build();
    let busy = gtk::Box::new(gtk::Orientation::Vertical, 14);
    busy.set_valign(gtk::Align::Center);
    busy.set_margin_start(48);
    busy.set_margin_end(48);
    busy.append(&gtk::Label::builder().label("Exporting…").css_classes(["title-2"]).build());
    busy.append(&progress);
    busy.append(&progress_label);
    busy.append(&cancel_btn);
    let result = adw::StatusPage::builder().icon_name("object-select-symbolic").title("Exported").build();
    result.add_css_class("compact");

    let form = gtk::Box::new(gtk::Orientation::Vertical, 0);
    page.set_vexpand(true);
    form.append(&page);
    form.append(&footer);
    let stack = gtk::Stack::builder().transition_type(gtk::StackTransitionType::Crossfade).build();
    stack.add_named(&form, Some("form"));
    stack.add_named(&busy, Some("busy"));
    stack.add_named(&result, Some("done"));
    let view = adw::ToolbarView::new();
    view.add_top_bar(&adw::HeaderBar::new());
    view.set_content(Some(&stack));
    dialog.set_child(Some(&view));

    // Read the rows into settings, update what depends on what, and the estimate.
    let read = {
        let (format_row, height_row, fps_row, speed_row, gpu_row, limit_row, target_row, quality_row, mode_row, kbps_row, norm_row, fade_row) = (
            format_row.clone(),
            height_row.clone(),
            fps_row.clone(),
            speed_row.clone(),
            gpu_row.clone(),
            limit_row.clone(),
            target_row.clone(),
            quality_row.clone(),
            mode_row.clone(),
            kbps_row.clone(),
            norm_row.clone(),
            fade_row.clone(),
        );
        let (height_spin, fps_spin, crf_spin, kbps_spin, lufs_spin, fade_spin) = (height_spin.clone(), fps_spin.clone(), crf_spin.clone(), kbps_spin.clone(), lufs_spin.clone(), fade_spin.clone());
        let (settings, job, estimate, video_group, size_group, audio_group, dir, name_row) =
            (settings.clone(), job.clone(), estimate.clone(), video_group.clone(), size_group.clone(), audio_group.clone(), dir.clone(), name_row.clone());
        Rc::new(move || {
            let mut s = settings.borrow_mut();
            s.format = format_row.selected() as usize;
            let custom_h = height_row.selected() as usize >= HEIGHTS.len();
            s.height = if custom_h { (height_spin.value() / 2.0).round() as u32 * 2 } else { HEIGHTS[height_row.selected() as usize].0 };
            let custom_fps = fps_row.selected() as usize >= RATES.len();
            s.fps = if custom_fps { fps_spin.value().round() as u32 } else { RATES[fps_row.selected() as usize].0 };
            s.speed = speed_row.selected() as usize;
            s.gpu = gpu_row.is_visible() && gpu_row.is_active();
            s.limit_size = limit_row.is_active();
            s.target_mb = target_row.value();
            s.quality = quality_row.selected() as usize;
            s.crf = crf_spin.value().round() as u32;
            s.audio_mode = mode_row.selected() as usize;
            let custom_kbps = kbps_row.selected() as usize >= AUDIO_KBPS.len();
            s.audio_kbps = if custom_kbps { kbps_spin.value().round() as u32 } else { AUDIO_KBPS[kbps_row.selected() as usize] };
            s.normalize = norm_row.is_active();
            s.lufs = lufs_spin.value();
            s.fade = fade_row.is_active();
            s.fade_secs = fade_spin.value();
            height_spin.set_visible(custom_h);
            fps_spin.set_visible(custom_fps);
            lufs_spin.set_visible(s.normalize);
            fade_spin.set_visible(s.fade);
            s.dir = Some(dir.borrow().clone());
            let f = s.format();
            format_row.set_subtitle(FORMATS[f.index()].2);
            video_group.set_visible(f.has_video());
            audio_group.set_visible(f.has_audio());
            // Size and quality are about the picture; GIF's is set by its palette.
            size_group.set_visible(f.has_video() && f != Format::Gif);
            limit_row.set_visible(f != Format::Gif && f.has_video());
            target_row.set_visible(s.limit_size && f != Format::Gif && f.has_video());
            quality_row.set_visible(!s.limit_size);
            crf_spin.set_visible(!s.limit_size && s.quality == CUSTOM_QUALITY);
            kbps_row.set_visible(f != Format::Wav && s.audio_mode != 2);
            kbps_spin.set_visible(kbps_row.is_visible() && custom_kbps);
            mode_row.set_visible(f.has_video());
            speed_row.set_visible(f.has_video() && f != Format::Gif);
            // Keep the file name's extension in step with the format.
            let text = name_row.text().to_string();
            // Only a real export extension is swapped; "20.53" in a time stays.
            let stem = match text.rsplit_once('.') {
                Some((stem, ext)) if FORMATS.iter().any(|f| f.0.ext() == ext) => stem.to_string(),
                _ => text.clone(),
            };
            let want = format!("{stem}.{}", f.ext());
            if want != text {
                name_row.set_text(&want);
            }
            let mb = estimate_mb(&s, &job);
            let (w, h) = out_size(&s, &job);
            let dur = crate::clip::format_duration(job.duration());
            let low = s.limit_size && f.has_video() && f != Format::Gif && target_kbps(&s, &job) < 400.0;
            let shape = if f.has_video() { format!("{w}×{h} · {:.0} fps · ", out_fps(&s, &job)) } else { String::new() };
            let approx = if s.limit_size && f.has_video() && f != Format::Gif { "" } else { "about " };
            estimate.set_text(&format!(
                "{shape}{dur} · {approx}{}{}",
                if mb >= 1000.0 { format!("{:.1} GB", mb / 1000.0) } else { format!("{mb:.0} MB") },
                if low { " · too small for good quality" } else { "" }
            ));
        })
    };
    for row in [&format_row, &height_row, &fps_row, &speed_row, &quality_row, &mode_row, &kbps_row] {
        let r = read.clone();
        row.connect_selected_notify(move |_| r());
    }
    for row in [&gpu_row, &limit_row, &norm_row, &fade_row] {
        let r = read.clone();
        row.connect_active_notify(move |_| r());
    }
    for row in [&target_row, &height_spin, &fps_spin, &crf_spin, &kbps_spin, &lufs_spin, &fade_spin] {
        let r = read.clone();
        row.connect_value_notify(move |_| r());
    }
    read();

    let (d, dir2, row2, r) = (dialog.clone(), dir.clone(), dir_row.clone(), read.clone());
    change.connect_clicked(move |_| {
        let (dir, row, r) = (dir2.clone(), row2.clone(), r.clone());
        let root = d.root().and_downcast::<gtk::Window>();
        let start = gio::File::for_path(&*dir.borrow());
        gtk::FileDialog::builder().title("Export To").initial_folder(&start).build().select_folder(root.as_ref(), gio::Cancellable::NONE, move |res| {
            if let Some(p) = res.ok().and_then(|f| f.path()) {
                row.set_subtitle(&p.display().to_string());
                *dir.borrow_mut() = p;
                r();
            }
        });
    });

    let (stack2, progress2, plabel, result2, d2) = (stack.clone(), progress.clone(), progress_label.clone(), result.clone(), dialog.clone());
    let cancel_child: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
    let cc = cancel_child.clone();
    cancel_btn.connect_clicked(move |_| {
        if let Some(mut ch) = cc.lock().unwrap().take() {
            let _ = ch.kill();
            let _ = ch.wait();
        }
    });
    let cc = cancel_child.clone();
    dialog.connect_closed(move |_| {
        if let Some(mut ch) = cc.lock().unwrap().take() {
            let _ = ch.kill();
            let _ = ch.wait();
        }
    });
    export_btn.connect_clicked(move |_| {
        read();
        save();
        let s = settings.borrow().clone();
        let dir = dir.borrow().clone();
        let _ = std::fs::create_dir_all(&dir);
        let mut file = name_row.text().trim().replace('/', "-");
        if file.is_empty() {
            file = format!("Clip.{}", s.format().ext());
        }
        let mut out = dir.join(&file);
        let stem = file.strip_suffix(&format!(".{}", s.format().ext())).unwrap_or(&file).to_string();
        let mut n = 2;
        while out.exists() {
            out = dir.join(format!("{stem} {n}.{}", s.format().ext()));
            n += 1;
        }
        let log = glib::tmp_dir().join(format!("clips-export-{}", std::process::id()));
        let passes = command(&s, &job, &out, &log);
        stack2.set_visible_child_name("busy");
        d2.set_can_close(true);
        progress2.set_fraction(0.0);
        plabel.set_text("Starting…");
        let (tx, rx) = async_channel::unbounded();
        run(passes, job.duration(), cancel_child.clone(), tx);
        let started = std::time::Instant::now();
        let (stack, progress, plabel, result, done, d) = (stack2.clone(), progress2.clone(), plabel.clone(), result2.clone(), done.clone(), d2.clone());
        glib::spawn_future_local(async move {
            while let Ok(msg) = rx.recv().await {
                match msg {
                    Progress::Fraction(f) => {
                        progress.set_fraction(f);
                        let el = started.elapsed().as_secs_f64();
                        let left = if f > 0.02 { el / f - el } else { 0.0 };
                        plabel.set_text(&if f > 0.02 { format!("{:.0}% · {} left", f * 100.0, crate::clip::format_duration(left)) } else { format!("{:.0}%", f * 100.0) });
                    }
                    Progress::Done(Ok(())) => {
                        for l in ["", ".x265", "-0.log", "-0.log.mbtree", ".x265.cutree"] {
                            let _ = std::fs::remove_file(format!("{}{l}", log.display()));
                        }
                        result.set_description(Some(&format!("Took {}", crate::clip::format_duration(started.elapsed().as_secs_f64()))));
                        let body = gtk::Box::new(gtk::Orientation::Vertical, 18);
                        body.append(&file_chip(&out));
                        let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                        row.set_halign(gtk::Align::Center);
                        let show = gtk::Button::builder().label("Show in Files").css_classes(["pill"]).build();
                        let o = out.clone();
                        show.connect_clicked(move |b| {
                            let root = b.root().and_downcast::<gtk::Window>();
                            gtk::FileLauncher::new(Some(&gio::File::for_path(&o))).open_containing_folder(root.as_ref(), gio::Cancellable::NONE, |_| {});
                        });
                        let copy = gtk::Button::builder().label("Copy").css_classes(["pill"]).build();
                        let o = out.clone();
                        copy.connect_clicked(move |b| {
                            crate::platform::copy_file(b, &o);
                            b.set_label("Copied");
                        });
                        let close = gtk::Button::builder().label("Done").css_classes(["pill", "suggested-action"]).build();
                        let dd = d.clone();
                        close.connect_clicked(move |_| {
                            dd.close();
                        });
                        row.append(&show);
                        row.append(&copy);
                        row.append(&close);
                        body.append(&row);
                        result.set_child(Some(&body));
                        stack.set_visible_child_name("done");
                        done(out.clone());
                        break;
                    }
                    Progress::Done(Err(e)) => {
                        let _ = std::fs::remove_file(&out);
                        stack.set_visible_child_name("form");
                        if e != "cancelled" {
                            let a = adw::AlertDialog::new(Some("Export Failed"), Some(&e));
                            a.add_response("ok", "OK");
                            a.present(Some(&d));
                        }
                        break;
                    }
                }
            }
        });
    });
    dialog.present(Some(parent));
    // Headless test: press Export right away.
    if std::env::var_os("CLIPS_EXPORT_RUN").is_some() {
        glib::timeout_add_local_once(std::time::Duration::from_millis(500), move || export_btn.emit_clicked());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job() -> Job {
        let src = |p: &str, audio| Source { path: p.into(), duration: 60.0, width: 1920, height: 1080, fps: 60.0, audio, audio_ids: vec![], audio_tags: vec![] };
        Job {
            sources: vec![src("/a.mp4", 2), src("/b.mp4", 1)],
            segments: vec![Segment { src: 0, start: 1.0, end: 5.0 }, Segment { src: 1, start: 10.0, end: 16.0 }],
            tracks: vec![Track { name: "Game".into(), volume: 1.0, muted: false }, Track { name: "Mic".into(), volume: 0.5, muted: false }],
        }
    }

    #[test]
    fn mixed_export() {
        let s = Settings::default();
        let cmd = command(&s, &job(), Path::new("/out.mp4"), Path::new("/tmp/log"));
        assert_eq!(cmd.len(), 1);
        let graph = &cmd[0][cmd[0].iter().position(|a| a == "-filter_complex").unwrap() + 1];
        assert!(graph.contains("[0:a:1]atrim=start=1.0000:end=5.0000"));
        // Second clip has no mic track: silence stands in for it.
        assert!(graph.contains("anullsrc=r=48000:cl=stereo,atrim=duration=6.0000[a1_1]"));
        assert!(graph.contains("amix=inputs=2"));
        assert!(graph.contains("concat=n=2:v=1:a=1[vc][ac0]"));
        assert!(cmd[0].contains(&"libx264".to_string()));
        assert_eq!(cmd[0].last().unwrap(), "/out.mp4");
    }

    #[test]
    fn size_limit_two_pass_and_muted_track() {
        let mut j = job();
        j.tracks[1].muted = true;
        let s = Settings { limit_size: true, target_mb: 10.0, ..Settings::default() };
        let cmd = command(&s, &j, Path::new("/out.mp4"), Path::new("/tmp/log"));
        assert_eq!(cmd.len(), 2);
        assert!(cmd[0].contains(&"-an".to_string()));
        let graph = &cmd[1][cmd[1].iter().position(|a| a == "-filter_complex").unwrap() + 1];
        assert!(!graph.contains("a:1]"), "muted track must not be read: {graph}");
        // 10 MB over 10 s minus 192k audio.
        let kbps = target_kbps(&s, &j);
        assert!((kbps - (10.0 * 8000.0 * 0.96 / 10.0 - 192.0)).abs() < 1.0, "{kbps}");
    }

    #[test]
    fn separate_tracks_and_gif() {
        let s = Settings { audio_mode: 1, format: 4, ..Settings::default() };
        let cmd = command(&s, &job(), Path::new("/out.mkv"), Path::new("/tmp/log"));
        let graph = &cmd[0][cmd[0].iter().position(|a| a == "-filter_complex").unwrap() + 1];
        assert!(graph.contains("concat=n=2:v=1:a=2"));
        assert!(cmd[0].contains(&"title=Mic".to_string()));
        let gif = Settings { format: 6, ..Settings::default() };
        let cmd = command(&gif, &job(), Path::new("/out.gif"), Path::new("/tmp/log"));
        let graph = &cmd[0][cmd[0].iter().position(|a| a == "-filter_complex").unwrap() + 1];
        assert!(graph.contains("palettegen") && graph.contains("a=0"));
        assert_eq!(out_size(&gif, &job()), (854, 480));
    }
}

/// Runs real ffmpeg exports of generated clips in every format: `cargo test -- --ignored`.
#[cfg(test)]
mod ffmpeg_tests {
    use super::*;
    use std::process::Command;

    fn make(path: &Path, tracks: &[u32], secs: u32) {
        let mut c = Command::new("ffmpeg");
        c.args(["-v", "error", "-y", "-f", "lavfi", "-i", &format!("testsrc2=size=640x360:rate=60:duration={secs}")]);
        for f in tracks {
            c.args(["-f", "lavfi", "-i", &format!("sine=frequency={f}:duration={secs}")]);
        }
        c.args(["-map", "0:v"]);
        for i in 0..tracks.len() {
            c.args(["-map", &format!("{}:a", i + 1)]);
        }
        c.args(["-c:v", "libx264", "-preset", "ultrafast", "-c:a", "aac"]).arg(path);
        assert!(c.status().unwrap().success());
    }

    fn streams(path: &Path) -> (f64, usize, usize) {
        let s = probe(path).expect("probe output");
        (s.duration, if s.width > 0 { 1 } else { 0 }, s.audio)
    }

    #[test]
    #[ignore]
    fn every_format() {
        let dir = std::env::temp_dir().join("clips-export-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("a.mp4"), dir.join("b.mp4"));
        make(&a, &[440, 880], 6);
        make(&b, &[330], 4);
        let job = Job {
            sources: vec![probe(&a).unwrap(), probe(&b).unwrap()],
            segments: vec![Segment { src: 0, start: 0.5, end: 2.5 }, Segment { src: 1, start: 1.0, end: 3.0 }, Segment { src: 0, start: 4.0, end: 5.0 }],
            tracks: vec![Track { name: "Game".into(), volume: 1.0, muted: false }, Track { name: "Mic".into(), volume: 0.6, muted: false }],
        };
        for (i, (format, label, _)) in FORMATS.iter().enumerate() {
            for (limit, separate) in [(false, false), (true, false), (false, true)] {
                if (limit && (!format.has_video() || *format == Format::Gif)) || (separate && !format.multi_audio()) {
                    continue;
                }
                let s = Settings { format: i, limit_size: limit, target_mb: 1.0, audio_mode: if separate { 1 } else { 0 }, speed: 0, ..Settings::default() };
                let out = dir.join(format!("out-{i}-{limit}-{separate}.{}", format.ext()));
                for pass in command(&s, &job, &out, &dir.join("log")) {
                    let o = Command::new("ffmpeg").args(&pass).output().unwrap();
                    assert!(o.status.success(), "{label} limit={limit} separate={separate}: {}", String::from_utf8_lossy(&o.stderr));
                }
                let (dur, v, aud) = streams(&out);
                let size = std::fs::metadata(&out).unwrap().len() as f64 / 1e6;
                println!("{label:14} limit={limit:5} separate={separate:5} -> {dur:.2}s video={v} audio={aud} {size:.2} MB");
                assert!((dur - 5.0).abs() < 0.25, "{label}: duration {dur}");
                assert_eq!(v == 1, format.has_video(), "{label}");
                let want_audio = if !format.has_audio() { 0 } else if separate { 2 } else { 1 };
                assert_eq!(aud, want_audio, "{label}");
                if limit {
                    assert!(size < 1.1, "{label}: {size} MB over the 1 MB target");
                }
            }
        }
    }
    /// Custom values instead of presets: odd size, frame rate, CRF, fade, loudness and audio bitrate.
    #[test]
    #[ignore]
    fn custom_values() {
        let dir = std::env::temp_dir().join("clips-export-custom");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.mp4");
        make(&a, &[440], 6);
        let job = Job { sources: vec![probe(&a).unwrap()], segments: vec![Segment { src: 0, start: 0.0, end: 6.0 }], tracks: vec![Track { name: "Game".into(), volume: 1.0, muted: false }] };
        let loudness = |path: &Path| -> f64 {
            let o = Command::new("ffmpeg").args(["-hide_banner", "-i"]).arg(path).args(["-af", "ebur128", "-f", "null", "-"]).output().unwrap();
            let err = String::from_utf8_lossy(&o.stderr);
            let tail = &err[err.rfind("Integrated loudness").unwrap()..];
            tail.split_whitespace().find_map(|w| w.parse::<f64>().ok()).unwrap()
        };
        let mut sizes = vec![];
        for (crf, lufs) in [(14, -14.0), (34, -26.0)] {
            let s = Settings { height: 300, fps: 48, quality: CUSTOM_QUALITY, crf, normalize: true, lufs, fade: true, fade_secs: 1.5, audio_kbps: 72, speed: 0, ..Settings::default() };
            let out = dir.join(format!("crf{crf}.mp4"));
            let args = command(&s, &job, &out, &dir.join("log")).remove(0);
            let joined = args.join(" ");
            assert!(joined.contains(&format!("-crf {crf}")) && joined.contains("d=1.500") && joined.contains("-b:a 72k"), "{joined}");
            let o = Command::new("ffmpeg").args(&args).output().unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
            let p = probe(&out).unwrap();
            assert_eq!((p.width, p.height), (534, 300));
            assert!((p.fps - 48.0).abs() < 0.01, "fps {}", p.fps);
            let l = loudness(&out);
            println!("crf {crf}: {:.0} kB, {l:.1} LUFS", std::fs::metadata(&out).unwrap().len() as f64 / 1e3);
            assert!((l - lufs).abs() < 2.0, "loudness {l}, want {lufs}");
            sizes.push(std::fs::metadata(&out).unwrap().len());
        }
        assert!(sizes[0] > sizes[1] * 2, "lower CRF must be much bigger: {sizes:?}");
    }
}

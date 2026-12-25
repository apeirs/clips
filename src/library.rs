//! Library storage, folder scanning, ffprobe metadata and ffmpeg thumbnails.
//! Everything here is plain Rust and runs on worker threads; the UI talks to it through `Msg`.

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::UNIX_EPOCH;

const VIDEO_EXT: &[&str] = &["mp4", "mkv", "webm", "mov", "m4v", "avi", "wmv", "flv", "ts"];

/// Folder names that say nothing about the game a clip belongs to.
const GENERIC_DIRS: &[&str] = &[
    "videos", "video", "clips", "replays", "replay", "recordings", "captures", "screencasts",
    "steelseries moments", "gpu screen recorder", "desktop", "capcut exports", "personal",
    "exported clips", "shared clips", "nvidia", "medal", "outplayed", "ideapad", "thinkpad", "downloads",
    "documents", "pictures", "camera roll", "screen recordings", "exports",
];

#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Meta {
    pub size: u64,
    pub mtime: i64,
    #[serde(default)]
    pub duration: f64,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    /// ffprobe could not read the file (truncated recording etc.); never shown.
    #[serde(default)]
    pub broken: bool,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub hidden: bool,
    /// Game chosen by the user; overrides detection.
    #[serde(default)]
    pub game: Option<String>,
    /// What the editor did to the clip; None when it is as recorded. The file itself never changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit: Option<Edit>,
}

/// A clip's saved edit: its cuts, the clips joined onto it and its audio mix.
#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
pub struct Edit {
    #[serde(default)]
    pub joined: Vec<PathBuf>,
    /// (file, start, end) in order; file 0 is the clip, the rest are `joined`.
    pub pieces: Vec<(usize, f64, f64)>,
    /// (volume, muted) per audio track.
    #[serde(default)]
    pub sound: Vec<(f64, bool)>,
}

#[derive(Serialize, Deserialize, Default)]
pub struct Store {
    pub folders: Vec<PathBuf>,
    pub clips: HashMap<String, Meta>,
    /// Last window width, height and maximized state.
    #[serde(default)]
    pub window: Option<(i32, i32, bool)>,
    #[serde(default)]
    pub recorder: crate::recorder::Recorder,
    /// Last export choices.
    #[serde(default)]
    pub export: crate::export::Settings,
    /// Settings → Updates → "Update Automatically" is off.
    #[serde(default)]
    pub manual_updates: bool,
    /// Settings version, for one-time upgrades in `load`.
    #[serde(default)]
    pub version: u32,
}

const VERSION: u32 = 2;

pub fn data_dir() -> PathBuf {
    gtk::glib::user_data_dir().join("clips")
}

fn store_path() -> PathBuf {
    data_dir().join("library.json")
}

pub fn art_dir() -> PathBuf {
    data_dir().join("art")
}

fn thumb_dir() -> PathBuf {
    crate::platform::cache_dir().join("thumbs")
}

impl Store {
    pub fn load() -> Store {
        let mut store: Store = std::fs::read(store_path())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        // First run (or a file from before versioning): start from the default folders.
        if store.version < VERSION {
            // The Videos folder, if there is one; more can be added in the app.
            for f in [crate::platform::videos_dir()].into_iter().filter(|p| p.is_dir()) {
                if !store.folders.contains(&f) {
                    store.folders.push(f);
                }
            }
            store.version = VERSION;
            store.save();
        }
        // Repair a shortcut an older version could save that Windows can't register: the character a
        // keyboard layout makes with Alt held, such as "<Alt>eth" for Alt+D on US International.
        let r = &mut store.recorder;
        let defaults = crate::recorder::Recorder::default();
        let mut fixed = false;
        for (key, default) in [(&mut r.save_key, defaults.save_key), (&mut r.record_key, defaults.record_key)] {
            if !key.is_empty() && !crate::recorder::shortcut_ok(key) {
                *key = default;
                fixed = true;
            }
        }
        if fixed {
            store.save();
        }
        store
    }

    pub fn save(&self) {
        let _ = std::fs::create_dir_all(data_dir());
        let tmp = store_path().with_extension("json.tmp");
        if let Ok(json) = serde_json::to_vec_pretty(self) {
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, store_path());
            }
        }
    }
}

pub enum Msg {
    Progress(usize, usize),
    /// Every clip found on disk, with fresh probe data (user fields are merged by the UI).
    Library(Vec<(String, Meta)>),
    Thumb(String),
    Done,
}

/// FNV-1a, stable across Rust versions so thumbnail names never change.
pub fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}

pub fn thumb_path(path: &str, meta: &Meta) -> PathBuf {
    thumb_dir().join(format!("{:016x}.jpg", fnv(&format!("{path}\0{}\0{}", meta.size, meta.mtime))))
}

fn walk(dir: &Path, seen: &mut HashSet<(u64, u64)>, out: &mut Vec<(PathBuf, std::fs::Metadata)>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            walk(&path, seen, out);
        } else if ft.is_file() || ft.is_symlink() {
            let is_video = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| VIDEO_EXT.contains(&e.to_ascii_lowercase().as_str()));
            if !is_video {
                continue;
            }
            let Ok(md) = std::fs::metadata(&path) else { continue };
            // Hardlinks / the same folder added twice show up once.
            if md.is_file() && seen.insert(crate::platform::file_id(&path, &md)) {
                out.push((path, md));
            }
        }
    }
}

fn probe(path: &Path) -> Option<(f64, u32, u32)> {
    let out = crate::platform::tool("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=width,height:format=duration", "-of", "json"])
        .arg(path)
        .output()
        .ok()?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let stream = v["streams"].get(0)?;
    let duration = v["format"]["duration"].as_str().and_then(|d| d.parse().ok()).unwrap_or(0.0);
    Some((duration, stream["width"].as_u64()? as u32, stream["height"].as_u64()? as u32))
}

fn make_thumb(path: &str, meta: &Meta) -> bool {
    let out = thumb_path(path, meta);
    let at = if meta.duration > 2.0 { meta.duration * 0.3 } else { 0.0 };
    let tmp = out.with_extension("tmp.jpg");
    let ok = crate::platform::tool("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y", "-ss", &format!("{at:.2}"), "-i", path])
        .args(["-frames:v", "1", "-vf", "scale=640:-2", "-q:v", "4", "-f", "image2"])
        .arg(&tmp)
        .status()
        .is_ok_and(|s| s.success())
        && tmp.exists();
    ok && std::fs::rename(&tmp, &out).is_ok()
}

/// Run `f` over `items` on `threads` worker threads.
fn par_each<T: Sync>(items: &[T], threads: usize, f: impl Fn(&T) + Sync) {
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..threads.max(1) {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(i) else { break };
                f(item);
            });
        }
    });
}

/// Scan `folders`, probe new or changed files, then create missing thumbnails.
pub fn spawn_scan(folders: Vec<PathBuf>, known: HashMap<String, Meta>, tx: async_channel::Sender<Msg>) {
    std::thread::spawn(move || {
        let threads = std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(2, 6);
        let mut seen = HashSet::new();
        let mut files = Vec::new();
        for folder in &folders {
            walk(folder, &mut seen, &mut files);
        }
        let total = files.len();
        let done = AtomicUsize::new(0);
        let results = Mutex::new(Vec::with_capacity(total));
        par_each(&files, threads, |(path, md)| {
            let key = path.to_string_lossy().into_owned();
            let mtime = md.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64);
            let meta = match known.get(&key) {
                Some(m) if m.size == md.len() && m.mtime == mtime && (m.broken || m.width > 0) => m.clone(),
                _ => {
                    let mut m = Meta { size: md.len(), mtime, ..Default::default() };
                    match probe(path) {
                        Some((d, w, h)) => (m.duration, m.width, m.height) = (d, w, h),
                        None => m.broken = true,
                    }
                    m
                }
            };
            results.lock().unwrap().push((key, meta));
            let n = done.fetch_add(1, Ordering::Relaxed) + 1;
            if n % 8 == 0 || n == total {
                let _ = tx.send_blocking(Msg::Progress(n, total));
            }
        });
        let results = results.into_inner().unwrap();
        let _ = tx.send_blocking(Msg::Library(results.clone()));

        let _ = std::fs::create_dir_all(thumb_dir());
        let mut todo: Vec<_> = results.into_iter().filter(|(p, m)| !m.broken && !thumb_path(p, m).exists()).collect();
        // Newest files first so the top of the grid fills in first.
        todo.sort_by_key(|(_, m)| -m.mtime);
        par_each(&todo, threads, |(path, meta)| {
            if make_thumb(path, meta) {
                let _ = tx.send_blocking(Msg::Thumb(path.clone()));
            }
        });
        let _ = tx.send_blocking(Msg::Done);
    });
}

// ---------------------------------------------------------------------------------------------
// Names: dates and games from file names

static DATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(20\d{2})[-_.](\d{2})[-_.](\d{2})(?:[-_ .T]+(?:- )?(\d{2})[-_.:](\d{2})[-_.:](\d{2})(?:\.\d+)?Z?)?").unwrap()
});
/// "Moments-clip-from-Aug-12-2023" / "MomentsclipfromMar292025" (SteelSeries shared clips).
static MONTH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)-?(\d{2})-?(20\d{2})").unwrap()
});
/// "28 Oct 2026 22.15" / "3 Dec 2026, 19:17": how Clips names exports and shows dates.
static DAY_MONTH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(\d{1,2}) (Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec) (20\d{2})(?:,? (\d{1,2})[.:](\d{2})(?:[.:](\d{2}))?)?").unwrap()
});
static COMPACT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(20\d{2})(\d{2})(\d{2})(?:[-_T]?(\d{2})(\d{2})(\d{2}))?").unwrap());

/// Recording time (local) from the file name, as a unix timestamp.
pub fn date_from_name(stem: &str) -> Option<i64> {
    use chrono::{Local, NaiveDate, TimeZone};
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    if let Some(c) = DAY_MONTH_RE.captures(stem) {
        let m = MONTHS.iter().position(|m| *m == &c[2])? as u32 + 1;
        let n = |i: usize, d: u32| c.get(i).map_or(Some(d), |x| x.as_str().parse::<u32>().ok());
        let (h, mi, sec) = if c.get(4).is_some() { (n(4, 0)?, n(5, 0)?, n(6, 0)?) } else { (12, 0, 0) };
        let dt = NaiveDate::from_ymd_opt(c[3].parse().ok()?, m, c[1].parse().ok()?)?.and_hms_opt(h, mi, sec)?;
        return Local.from_local_datetime(&dt).earliest().map(|d| d.timestamp());
    }
    if let Some(c) = MONTH_RE.captures(stem) {
        let m = MONTHS.iter().position(|m| *m == &c[1])? as u32 + 1;
        let dt = NaiveDate::from_ymd_opt(c[3].parse().ok()?, m, c[2].parse().ok()?)?.and_hms_opt(12, 0, 0)?;
        return Local.from_local_datetime(&dt).earliest().map(|d| d.timestamp());
    }
    let caps = DATE_RE.captures(stem).or_else(|| COMPACT_RE.captures(stem))?;
    let n = |i: usize| caps.get(i).and_then(|m| m.as_str().parse::<u32>().ok());
    let dt = NaiveDate::from_ymd_opt(n(1)? as i32, n(2)?, n(3)?)?.and_hms_opt(n(4).unwrap_or(0), n(5).unwrap_or(0), n(6).unwrap_or(0))?;
    Local.from_local_datetime(&dt).earliest().map(|d| d.timestamp())
}

/// Game a clip belongs to, from the file name ("Fortnite__2024-…" as SteelSeries names them) or
/// from the folder it is in (per-game folders as GPU Screen Recorder, NVIDIA and Medal make them).
pub fn detect_game(path: &Path, roots: &[PathBuf]) -> Option<String> {
    let stem = path.file_stem()?.to_string_lossy();
    if let Some((prefix, _)) = stem.split_once("__") {
        return match prefix {
            "DESKTOPCAPTURE" => None,
            "Minecraft-Launcher" => Some("Minecraft".into()),
            p => Some(p.replace('-', " ")),
        };
    }
    let lower = stem.to_lowercase();
    if lower.starts_with("roblox") {
        return Some("Roblox".into());
    }
    if lower.starts_with("content_warning_") {
        return Some("Content Warning".into());
    }
    let parent = path.parent()?;
    if roots.iter().any(|r| r == parent) {
        return None;
    }
    let name = parent.file_name()?.to_string_lossy();
    (!GENERIC_DIRS.contains(&name.to_lowercase().as_str())).then(|| name.into_owned())
}

/// True when the file name is only a date, a game prefix and generic words, so the UI can show
/// a friendly date instead of "Fortnite__2024-12-03__15-49-19".
pub fn name_is_generic(stem: &str, game: Option<&str>) -> bool {
    let mut s = DATE_RE.replace_all(stem, "").into_owned();
    s = DAY_MONTH_RE.replace_all(&s, "").into_owned();
    s = COMPACT_RE.replace_all(&s, "").into_owned();
    let mut s = s.to_lowercase();
    for w in ["desktopcapture", "minecraft-launcher", "robloxapp", "roblox", "replay", "desktop", "clip", "recording"] {
        s = s.replace(w, "");
    }
    if let Some(g) = game {
        s = s.replace(&g.to_lowercase().replace(' ', "-"), "").replace(&g.to_lowercase(), "");
    }
    !s.chars().any(|c| c.is_alphabetic())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        use chrono::{Local, TimeZone};
        let at = |y, mo, d, h, mi, s| Local.with_ymd_and_hms(y, mo, d, h, mi, s).unwrap().timestamp();
        assert_eq!(date_from_name("Fortnite__2024-12-03__15-49-19"), Some(at(2024, 12, 3, 15, 49, 19)));
        assert_eq!(date_from_name("Replay_2026-10-28_22-11-54"), Some(at(2026, 10, 28, 22, 11, 54)));
        assert_eq!(date_from_name("Desktop 2024.05.30 - 19.36.35.02"), Some(at(2024, 5, 30, 19, 36, 35)));
        assert_eq!(date_from_name("Roblox-2025-05-31T20_05_34.934Z"), Some(at(2025, 5, 31, 20, 5, 34)));
        assert_eq!(date_from_name("robloxapp-20250207-1739088"), Some(at(2025, 2, 7, 17, 39, 8)));
        assert_eq!(date_from_name("2025-01-11 16-31-55"), Some(at(2025, 1, 11, 16, 31, 55)));
        assert_eq!(date_from_name("0329"), None);
        assert_eq!(date_from_name("Moments-clip-from-Aug-12-2023"), Some(at(2023, 8, 12, 12, 0, 0)));
        assert_eq!(date_from_name("28 Oct 2026 22.15"), Some(at(2026, 10, 28, 22, 15, 0)));
        assert_eq!(date_from_name("osu! 3 Dec 2026 19.17 (edit)"), Some(at(2026, 12, 3, 19, 17, 0)));
        assert_eq!(date_from_name("3 Dec 2026, 19:17"), Some(at(2026, 12, 3, 19, 17, 0)));
        assert_eq!(date_from_name("MomentsclipfromMar292025"), Some(at(2025, 3, 29, 12, 0, 0)));
        assert_eq!(date_from_name("Clip_2026-12-03_18-01-02"), Some(at(2026, 12, 3, 18, 1, 2)));
    }

    #[test]
    fn games() {
        let roots = vec![PathBuf::from("/v")];
        let g = |p: &str| detect_game(Path::new(p), &roots);
        assert_eq!(g("/v/SteelSeries Moments/Grand-Theft-Auto-V__2024-01-01__10-00-00.mp4").as_deref(), Some("Grand Theft Auto V"));
        assert_eq!(g("/v/SteelSeries Moments/DESKTOPCAPTURE__2024-01-01__10-00-00.mp4"), None);
        assert_eq!(g("/v/SteelSeries Moments/Minecraft-Launcher__2024-01-01__10-00-00.mp4").as_deref(), Some("Minecraft"));
        assert_eq!(g("/v/Roblox/robloxapp-20250207-1739088.wmv").as_deref(), Some("Roblox"));
        assert_eq!(g("/v/Replay_2026-10-28_22-11-54.mp4"), None);
        assert_eq!(g("/v/Counter-Strike 2/Replay_2026-10-28_22-11-54.mp4").as_deref(), Some("Counter-Strike 2"));
        assert_eq!(g("/v/CapCut exports/0329.mp4"), None);
        assert_eq!(g("/v/Desktop/content_warning_7a1bf931.webm").as_deref(), Some("Content Warning"));
        assert_eq!(g("/v/Clips/Fortnite/Clip_2026-12-03_18-01-02.mp4").as_deref(), Some("Fortnite"));
        assert_eq!(g("/v/Clips/Clip_2026-12-03_18-01-02.mp4"), None);
    }

    #[test]
    fn generic_names() {
        assert!(name_is_generic("Fortnite__2024-12-03__15-49-19", Some("Fortnite")));
        assert!(name_is_generic("Grand-Theft-Auto-V__2024-12-03__15-49-19", Some("Grand Theft Auto V")));
        assert!(name_is_generic("Replay_2026-10-28_22-11-54", None));
        assert!(name_is_generic("Clip_2026-10-28_22-11-54", Some("Fortnite")));
        assert!(name_is_generic("Recording_2026-10-28_22-11-54_2", None));
        assert!(name_is_generic("robloxapp-20250207-1739088", Some("Roblox")));
        assert!(name_is_generic("Roblox-2025-05-31T20_05_34.934Z", Some("Roblox")));
        assert!(name_is_generic("Desktop 2024.05.30 - 19.36.35.02", None));
        assert!(!name_is_generic("insane clutch", None));
        assert!(!name_is_generic("earth_stops", None));
    }
}

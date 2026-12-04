//! Instant replay. Settings, naming and game detection are shared; the recorder itself is
//! platform code: GPU Screen Recorder under systemd on Linux (`linux.rs`), an in-process
//! GStreamer capture in a background tray process on Windows (`win.rs`, `capture.rs`).

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[cfg(not(windows))]
mod linux;
#[cfg(not(windows))]
pub use linux::*;

#[cfg(windows)]
mod capture;
#[cfg(windows)]
mod win;
#[cfg(windows)]
pub use win::*;

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct Recorder {
    pub enabled: bool,
    /// Replay buffer length; a saved clip is this long.
    pub seconds: u32,
    pub fps: u32,
    /// Quality: medium, high, very_high, ultra, or custom (`bitrate`).
    pub quality: String,
    /// Video bitrate in kbit/s for the custom quality.
    pub bitrate: u32,
    pub mic: bool,
    /// Apps recorded on their own audio track, e.g. Discord. Linux: PipeWire app names
    /// ("WEBRTC VoiceEngine"); Windows: program names ("Discord").
    pub apart: Vec<String>,
    pub save_key: String,
    pub record_key: String,
    pub dir: PathBuf,
}

impl Default for Recorder {
    fn default() -> Self {
        Recorder {
            enabled: false,
            seconds: 60,
            fps: 60,
            quality: "very_high".into(),
            bitrate: 25000,
            mic: false,
            // Discord voice on its own track, so a clip can be shared without the call.
            apart: vec![if cfg!(windows) { "Discord" } else { "WEBRTC VoiceEngine" }.into()],
            save_key: "<Alt>F9".into(),
            record_key: "<Alt>F11".into(),
            dir: crate::platform::videos_dir().join("Clips"),
        }
    }
}

impl Recorder {
    /// Video bitrate in kbit/s. Constant bitrate keeps the in-memory buffer a predictable size.
    pub fn kbps(&self) -> u32 {
        match self.quality.as_str() {
            "medium" => 8000,
            "high" => 15000,
            "ultra" => 40000,
            "custom" => self.bitrate.clamp(1000, 150_000),
            _ => 25000,
        }
    }
}

/// Memory the replay buffer takes at these settings, in MB (video, plus a little for sound).
pub fn buffer_mb(r: &Recorder) -> f64 {
    (r.kbps() as f64 + 400.0) * r.seconds as f64 / 8000.0
}

fn buffer_dir(r: &Recorder) -> PathBuf {
    r.dir.join(".incoming")
}

/// The application behind an audio stream name.
pub fn app_label(app: &str) -> String {
    match app {
        "WEBRTC VoiceEngine" => "Discord".into(),
        a => a.strip_prefix("PipeWire ALSA [").and_then(|a| a.strip_suffix(']')).unwrap_or(a).to_string(),
    }
}

/// Name an audio track after the application it came from, from its title or handler tag (GPU Screen
/// Recorder, SteelSeries, Discord and others). Desktop or game sound is named after `game`, the clip's game.
/// None when the tag says nothing useful.
pub fn track_label(tag: &str, game: &str) -> Option<String> {
    let game = if game.is_empty() { "Desktop" } else { game };
    let tag = tag.trim().trim_matches('"');
    if let Some(list) = tag.strip_prefix("Devices: ") {
        return Some(list.split(", ").map(|d| match d { "Default output" => game, "Default input" => "Microphone", d => d }).collect::<Vec<_>>().join(" + "));
    }
    if tag.starts_with("All applications except: ") {
        return Some(game.into());
    }
    if let Some(list) = tag.strip_prefix("Applications: ") {
        return Some(list.split(", ").map(app_label).collect::<Vec<_>>().join(" + "));
    }
    // Discord clips: "<user id>:voice" and so on.
    if let Some((_, kind)) = tag.split_once(':').filter(|(id, _)| !id.is_empty() && id.chars().all(|c| c.is_ascii_digit())) {
        return Some(match kind { "all" => format!("{game} + Discord"), "voice" => "Discord".into(), "application" => game.into(), k => k.into() });
    }
    let low = tag.to_lowercase();
    if tag.is_empty() || low.contains("handle") || low.contains("media") || low == "simple_aac" || low == "stereo" {
        return None;
    }
    // SteelSeries Sonar channels.
    Some(match tag { "Game" => game, "Mic" => "Microphone", "Chat" => "Discord", t => t }.into())
}

/// Default names of the recorded tracks, in order: everything else, each separated app, the microphone.
pub fn track_names_for(r: &Recorder) -> Vec<String> {
    let mut names = vec!["Desktop".to_string()];
    names.extend(r.apart.iter().map(|a| app_label(a)));
    if r.mic {
        names.push("Microphone".into());
    }
    names
}

/// Move a freshly saved file to `<clips dir>/<game>/<kind>_<date>.mp4` (or the clips dir root) and
/// name its tracks after the apps they came from.
fn file_clip(r: &Recorder, saved: &Path, kind: &str, game: Option<String>) -> (PathBuf, Option<String>) {
    let dir = match &game {
        Some(g) => r.dir.join(g.replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], " ").trim()),
        None => r.dir.clone(),
    };
    let _ = std::fs::create_dir_all(&dir);
    let stamp = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S");
    let mut dest = dir.join(format!("{kind}_{stamp}.mp4"));
    let mut n = 2;
    while dest.exists() {
        dest = dir.join(format!("{kind}_{stamp}_{n}.mp4"));
        n += 1;
    }
    let dest = match std::fs::rename(saved, &dest) {
        Ok(()) => dest,
        Err(_) => saved.to_path_buf(),
    };
    // The separated apps by name, the rest after what is playing.
    let mut names = track_names_for(r);
    let apart: Vec<String> = r.apart.iter().map(|a| app_label(a)).collect();
    let others: Vec<String> = playing_apps(game.as_deref()).into_iter().filter(|a| !apart.contains(a)).collect();
    names[0] = if others.is_empty() { game.clone().unwrap_or_else(|| "Desktop".into()) } else { others.join(" + ") };
    set_track_names(&dest, &names);
    (dest, game)
}

/// Tell an open Clips window to pick up the new file right away.
fn refresh_app() {
    use gtk::glib::variant::ToVariant;
    let Ok(bus) = gtk::gio::bus_get_sync(gtk::gio::BusType::Session, gtk::gio::Cancellable::NONE) else { return };
    let platform = std::collections::HashMap::<&str, gtk::glib::Variant>::new();
    let args = ("rescan", Vec::<gtk::glib::Variant>::new(), platform).to_variant();
    if let Err(e) = bus.call_sync(
        Some(crate::APP_ID),
        "/org/local/Clips",
        "org.freedesktop.Application",
        "ActivateAction",
        Some(&args),
        None,
        gtk::gio::DBusCallFlags::NO_AUTO_START,
        2000,
        gtk::gio::Cancellable::NONE,
    ) {
        // ServiceUnknown just means the Clips window isn't open; it rescans when it opens.
        if !e.message().contains("ServiceUnknown") {
            eprintln!("refresh: {e}");
        }
    }
}

fn clip_length(r: &Recorder) -> String {
    if r.seconds % 60 == 0 { format!("{} min", r.seconds / 60) } else { format!("{} s", r.seconds) }
}

/// Can this accelerator be a global shortcut here? Windows hotkeys take only keys with a
/// virtual-key code; the Linux recorder takes any key GTK reports.
pub fn shortcut_ok(accel: &str) -> bool {
    !cfg!(windows) || win_hotkey(accel).is_some()
}

/// A GTK accelerator ("<Alt>F9", "<Control><Shift>s", "Scroll_Lock") as Windows hotkey modifiers and
/// virtual-key code.
#[cfg_attr(not(windows), allow(dead_code))]
fn win_hotkey(accel: &str) -> Option<(u32, u32)> {
    const ALT: u32 = 1;
    const CONTROL: u32 = 2;
    const SHIFT: u32 = 4;
    const WIN: u32 = 8;
    let mut mods = 0;
    let mut rest = accel.trim();
    while let Some(s) = rest.strip_prefix('<') {
        let (m, r) = s.split_once('>')?;
        mods |= match m.to_lowercase().as_str() {
            "alt" | "mod1" => ALT,
            "control" | "ctrl" | "primary" => CONTROL,
            "shift" => SHIFT,
            "super" | "meta" | "hyper" => WIN,
            _ => return None,
        };
        rest = r;
    }
    if let Some(n) = rest.strip_prefix('F').and_then(|n| n.parse::<u32>().ok()).filter(|n| (1..=24).contains(n)) {
        return Some((mods, 0x70 + n - 1));
    }
    if let Some(d) = rest.strip_prefix("KP_").and_then(|d| d.parse::<u32>().ok()).filter(|d| *d <= 9) {
        return Some((mods, 0x60 + d));
    }
    let mut chars = rest.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        if c.is_ascii_alphanumeric() {
            return Some((mods, c.to_ascii_uppercase() as u32));
        }
    }
    let vk = match rest {
        "Scroll_Lock" => 0x91,
        "Pause" | "Break" => 0x13,
        "Print" | "Sys_Req" => 0x2C,
        "Insert" => 0x2D,
        "Delete" => 0x2E,
        "Home" => 0x24,
        "End" => 0x23,
        "Page_Up" | "Prior" => 0x21,
        "Page_Down" | "Next" => 0x22,
        "space" => 0x20,
        "Return" => 0x0D,
        "Tab" => 0x09,
        "BackSpace" => 0x08,
        "Escape" => 0x1B,
        "Left" => 0x25,
        "Up" => 0x26,
        "Right" => 0x27,
        "Down" => 0x28,
        "Menu" => 0x5D,
        "grave" => 0xC0,
        "minus" => 0xBD,
        "equal" => 0xBB,
        "comma" => 0xBC,
        "period" => 0xBE,
        "slash" => 0xBF,
        "semicolon" => 0xBA,
        "apostrophe" => 0xDE,
        "bracketleft" => 0xDB,
        "bracketright" => 0xDD,
        "backslash" => 0xDC,
        "KP_Add" => 0x6B,
        "KP_Subtract" => 0x6D,
        "KP_Multiply" => 0x6A,
        "KP_Divide" => 0x6F,
        "KP_Decimal" => 0x6E,
        "KP_Enter" => 0x0D,
        _ => return None,
    };
    Some((mods, vk))
}

// ---------------------------------------------------------------------------------------------
// Which game is running (for naming clips)

/// Windows helpers that run next to every game and are never the game itself.
const HELPER_EXES: &[&str] = &[
    "explorer", "services", "winedevice", "plugplay", "svchost", "rpcss", "tabtip", "start", "steam", "conhost",
    "wineboot", "winedbg", "xalia", "steamwebhelper", "epicgameslauncher", "epicwebhelper", "epiconlineservices",
    "epiconlineserviceshost", "easyanticheat", "easyanticheat_eos", "easyanticheat_eos_setup", "crashreportclient",
    "unrealcefsubprocess", "battle.net", "agent", "blizzard error", "uninstall", "setup", "redistributable",
    "fortnitebootstrapper", "fortnitelauncher", "beservice", "vcredist_x64", "dxsetup", "wmplayer", "iexplore",
    "rundll32", "cmd", "msiexec", "regsvr32", "winemenubuilder", "mscorsvw", "ngen",
];

/// Exe names that don't say the game's name.
fn known_exe(stem: &str) -> Option<&'static str> {
    Some(match stem {
        "fortniteclient-win64-shipping" => "Fortnite",
        "cs2" => "Counter-Strike 2",
        "r5apex" | "r5apex_dx12" => "Apex Legends",
        "valorant-win64-shipping" => "VALORANT",
        "rocketleague" => "Rocket League",
        "gta5" | "gta5_enhanced" => "Grand Theft Auto V",
        "rdr2" => "Red Dead Redemption 2",
        "eldenring" => "ELDEN RING",
        "b1-win64-shipping" => "Black Myth Wukong",
        "rustclient" => "Rust",
        "overwatch" => "Overwatch 2",
        "robloxplayerbeta" => "Roblox",
        "osu!" => "osu!",
        "leagueclient" | "league of legends" => "League of Legends",
        "minecraft.windows" => "Minecraft",
        _ => return None,
    })
}

/// The game a Windows program is, from its path (a known exe, `steam` (the Steam app's name),
/// `...\steamapps\common\<Game>\...` or its cleaned-up name). None for launchers, helpers and Windows itself.
fn game_from_exe_path(exe_path: &str, steam: impl Fn() -> Option<String>) -> Option<String> {
    let lp = exe_path.to_lowercase().replace('\\', "/");
    if lp.contains("/windows/") || lp.contains("system32") || lp.contains("/steam.exe") || lp.contains("/epic games/launcher") || lp.contains("common files") {
        return None;
    }
    let stem = lp.rsplit('/').next()?.trim_end_matches(".exe").to_string();
    if HELPER_EXES.contains(&stem.as_str()) || stem.contains("crash") || stem.contains("anticheat") || stem.contains("launcher") {
        return None;
    }
    if let Some(name) = known_exe(&stem) {
        return Some(name.into());
    }
    if let Some(name) = steam() {
        return Some(name);
    }
    // steamapps/common/<Game>/... names the game exactly.
    if let Some(i) = lp.find("steamapps/common/") {
        let rest = &exe_path.replace('\\', "/")[i + "steamapps/common/".len()..];
        if let Some(dir) = rest.split('/').next().filter(|d| !d.is_empty()) {
            return Some(dir.to_string());
        }
    }
    let raw = exe_path.replace('\\', "/");
    let stem = raw.rsplit('/').next()?;
    let stem = stem.strip_suffix(".exe").or_else(|| stem.strip_suffix(".EXE")).unwrap_or(stem);
    let clean = stem.trim_end_matches("-Win64-Shipping").trim_end_matches("-Shipping").trim_end_matches("_x64").trim_end_matches("x64");
    (!clean.is_empty()).then(|| clean.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_labels() {
        let l = |t| track_label(t, "osu!");
        assert_eq!(l("Devices: Default output").as_deref(), Some("osu!"));
        assert_eq!(track_label("Devices: Default output", "").as_deref(), Some("Desktop"));
        assert_eq!(l("Devices: Default input").as_deref(), Some("Microphone"));
        assert_eq!(l("\"Devices: Default output, Default input\"").as_deref(), Some("osu! + Microphone"));
        assert_eq!(l("Applications: WEBRTC VoiceEngine").as_deref(), Some("Discord"));
        assert_eq!(l("Applications: PipeWire ALSA [osu!], Firefox").as_deref(), Some("osu! + Firefox"));
        assert_eq!(l("All applications except: WEBRTC VoiceEngine").as_deref(), Some("osu!"));
        assert_eq!(l("441581874440306698:voice").as_deref(), Some("Discord"));
        assert_eq!(l("441581874440306698:application").as_deref(), Some("osu!"));
        assert_eq!(l("0:all").as_deref(), Some("osu! + Discord"));
        assert_eq!(l("Mic").as_deref(), Some("Microphone"));
        assert_eq!(l("Chat").as_deref(), Some("Discord"));
        assert_eq!(l("Game").as_deref(), Some("osu!"));
        for generic in ["SoundHandler", "SoundHandle", "Core Media Audio", "ISO Media file produced by Google Inc.", "Bento4 Sound Handler", "OBS Audio Handler", "simple_aac", ""] {
            assert_eq!(l(generic), None, "{generic}");
        }
    }

    #[test]
    fn hotkeys() {
        assert_eq!(win_hotkey("<Alt>F9"), Some((1, 0x78)));
        assert_eq!(win_hotkey("<Control><Shift>s"), Some((6, b'S' as u32)));
        assert_eq!(win_hotkey("<Primary>F11"), Some((2, 0x7A)));
        assert_eq!(win_hotkey("Scroll_Lock"), Some((0, 0x91)));
        assert_eq!(win_hotkey("<Super>Print"), Some((8, 0x2C)));
        assert_eq!(win_hotkey("<Alt>KP_5"), Some((1, 0x65)));
        assert_eq!(win_hotkey("<Hyperx>F9"), None);
        assert_eq!(win_hotkey("dead_acute"), None);
        // What an older Clips saved for Alt+D on US International.
        assert_eq!(win_hotkey("<Alt>eth"), None);
        assert_eq!(win_hotkey("<Alt>d"), Some((1, b'D' as u32)));
    }

    #[test]
    fn games_from_exe_paths() {
        let g = |p| game_from_exe_path(p, || None);
        assert_eq!(g(r"C:\Program Files\Epic Games\Fortnite\FortniteGame\Binaries\Win64\FortniteClient-Win64-Shipping.exe").as_deref(), Some("Fortnite"));
        assert_eq!(g(r"D:\SteamLibrary\steamapps\common\Hollow Knight\hollow_knight.exe").as_deref(), Some("Hollow Knight"));
        assert_eq!(g(r"C:\Users\me\AppData\Local\osulazer\current\osu!.exe").as_deref(), Some("osu!"));
        assert_eq!(g(r"C:\Windows\explorer.exe"), None);
        assert_eq!(g(r"C:\Program Files (x86)\Steam\steam.exe"), None);
        assert_eq!(g(r"C:\Games\MyGame\MyGame-Win64-Shipping.exe").as_deref(), Some("MyGame"));
        assert_eq!(g(r"C:\Riot Games\Riot Client\RiotClientServices.exe").as_deref(), Some("RiotClientServices"));
    }
}

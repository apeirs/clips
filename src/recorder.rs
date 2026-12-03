//! Instant replay: a systemd user service runs GPU Screen Recorder (Flatpak) with a replay buffer
//! and an IPC socket. `clips --save` asks it to save the buffer, files the clip under the game
//! that is running, and plays a sound; `clips --record` starts/stops a full recording.

use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const GSR_APP: &str = "com.dec05eba.gpu_screen_recorder";
const UNIT: &str = "clips-replay.service";
const KEYS_SCHEMA: &str = "org.gnome.settings-daemon.plugins.media-keys";
const KEY_SCHEMA: &str = "org.gnome.settings-daemon.plugins.media-keys.custom-keybinding";
const KEY_BASE: &str = "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/";

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct Recorder {
    pub enabled: bool,
    /// Replay buffer length; a saved clip is this long.
    pub seconds: u32,
    pub fps: u32,
    /// GPU Screen Recorder quality: medium, high, very_high, ultra.
    pub quality: String,
    pub mic: bool,
    /// Apps recorded on their own audio track (names from `--list-application-audio`), e.g. Discord voice.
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
            mic: false,
            // Discord voice on its own track, so a clip can be shared without the call.
            apart: vec!["WEBRTC VoiceEngine".into()],
            save_key: "<Alt>F9".into(),
            record_key: "<Alt>F11".into(),
            dir: gtk::glib::home_dir().join("Videos").join("Clips"),
        }
    }
}

fn runtime_dir() -> PathBuf {
    gtk::glib::user_runtime_dir()
}

/// The Flatpak shares $XDG_RUNTIME_DIR/app/<id> with the host, so the socket is reachable from here.
fn socket_path() -> PathBuf {
    runtime_dir().join("app").join(GSR_APP).join("clips-gsr.sock")
}

fn recording_flag() -> PathBuf {
    runtime_dir().join("clips-recording")
}

fn buffer_dir(r: &Recorder) -> PathBuf {
    r.dir.join(".incoming")
}

fn unit_path() -> PathBuf {
    gtk::glib::user_config_dir().join("systemd/user").join(UNIT)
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

/// Apps whose sound is playing right now (PipeWire output streams that are running), named for people.
/// Wine/Proton streams carry the game's name instead of "wine64-preloader" and the like.
pub fn playing_apps(game: Option<&str>) -> Vec<String> {
    let Ok(out) = Command::new("pw-dump").output() else { return vec![] };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else { return vec![] };
    let mut apps: Vec<String> = vec![];
    for o in v.as_array().into_iter().flatten() {
        let props = &o["info"]["props"];
        if props["media.class"] != "Stream/Output/Audio" || o["info"]["state"] != "running" {
            continue;
        }
        let raw = props["application.name"].as_str().or(props["node.name"].as_str()).unwrap_or_default();
        let bin = props["application.process.binary"].as_str().unwrap_or_default().to_lowercase();
        let wine = bin.contains("wine") || bin.ends_with(".exe") || raw.to_lowercase().ends_with(".exe") || raw.to_lowercase().contains("wine");
        let name = match (wine, game) {
            (true, Some(g)) => g.to_string(),
            _ => app_label(raw),
        };
        if !name.is_empty() && name != "clips" && !apps.contains(&name) {
            apps.push(name);
        }
    }
    // The game first.
    if let Some(i) = game.and_then(|g| apps.iter().position(|a| a == g)) {
        let g = apps.remove(i);
        apps.insert(0, g);
    }
    apps
}

/// One GPU Screen Recorder audio source per track, with the track's name: everything else, each
/// separated app, then the microphone. Separate tracks let the editor mute or mix them later.
pub fn audio_tracks(r: &Recorder) -> Vec<(String, String)> {
    let mut tracks = vec![if r.apart.is_empty() {
        ("default_output".to_string(), "Desktop".to_string())
    } else {
        (r.apart.iter().map(|a| format!("app-inverse:{a}")).collect::<Vec<_>>().join("|"), "Desktop".to_string())
    }];
    tracks.extend(r.apart.iter().map(|a| (format!("app:{a}"), app_label(a))));
    if r.mic {
        tracks.push(("default_input".into(), "Microphone".into()));
    }
    tracks
}

/// Apps that are playing sound right now, as GPU Screen Recorder names them.
pub fn audio_apps() -> Vec<String> {
    Command::new("flatpak")
        .args(["run", "--command=gpu-screen-recorder", GSR_APP, "--list-application-audio"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().map(str::trim).filter(|l| !l.is_empty() && *l != "clips").map(String::from).collect())
        .unwrap_or_default()
}

/// Track names live in an extended attribute on the clip, so they survive moves and renames.
const TRACKS_XATTR: &str = "user.clips.tracks";

pub fn set_track_names(path: &Path, names: &[String]) {
    use std::os::unix::ffi::OsStrExt;
    let (Ok(p), Ok(k)) = (std::ffi::CString::new(path.as_os_str().as_bytes()), std::ffi::CString::new(TRACKS_XATTR)) else { return };
    let v = names.join("\n");
    unsafe { libc::setxattr(p.as_ptr(), k.as_ptr(), v.as_ptr().cast(), v.len(), 0) };
}

pub fn track_names(path: &Path) -> Vec<String> {
    use std::os::unix::ffi::OsStrExt;
    let (Ok(p), Ok(k)) = (std::ffi::CString::new(path.as_os_str().as_bytes()), std::ffi::CString::new(TRACKS_XATTR)) else { return vec![] };
    let mut buf = vec![0u8; 1024];
    let n = unsafe { libc::getxattr(p.as_ptr(), k.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    if n <= 0 {
        return vec![];
    }
    String::from_utf8_lossy(&buf[..n as usize]).split('\n').map(String::from).collect()
}

fn unit_text(r: &Recorder) -> String {
    let audio = audio_tracks(r).iter().map(|(src, _)| format!("-a \"{src}\"")).collect::<Vec<_>>().join(" ");
    let token = gtk::glib::user_config_dir().join("clips/portal-token");
    format!(
        "# Written by Clips (~/src/clips); change settings in the app, not here.\n\
         [Unit]\n\
         Description=Clips instant replay (GPU Screen Recorder)\n\
         After=graphical-session.target pipewire.service\n\
         PartOf=graphical-session.target\n\
         \n\
         [Service]\n\
         ExecStartPre=/usr/bin/mkdir -p \"{buf}\"\n\
         ExecStart=/usr/bin/flatpak run --die-with-parent --command=gpu-screen-recorder {app} -w portal -restore-portal-session yes \
         -portal-session-token-filepath \"{token}\" -c mp4 -k h264 -f {fps} -bm cbr -q {kbps} -r {secs} -replay-storage ram \
         {audio} -o \"{buf}\" -ro \"{buf}\" -ipc \"{sock}\"\n\
         # Flatpak runs the recorder in its own scope; make sure the old one is gone before a restart.\n\
         ExecStopPost=-/usr/bin/pkill -f \"clips-gsr[.]sock\"\n\
         # A refused screen-share dialog exits with an error: don't ask again until the next login.\n\
         Restart=on-abnormal\n\
         RestartSec=5\n\
         \n\
         [Install]\n\
         WantedBy=graphical-session.target\n",
        buf = buffer_dir(r).display(),
        app = GSR_APP,
        token = token.display(),
        fps = r.fps,
        // Constant bitrate keeps the in-memory replay buffer a predictable size (GSR's advice for replay).
        kbps = match r.quality.as_str() {
            "medium" => 8000,
            "high" => 15000,
            "ultra" => 40000,
            _ => 25000,
        },
        secs = r.seconds,
        audio = audio,
        sock = socket_path().display(),
    )
}

fn systemctl(args: &[&str]) -> bool {
    Command::new("systemctl").arg("--user").args(args).status().is_ok_and(|s| s.success())
}

pub fn is_running() -> bool {
    systemctl(&["--quiet", "is-active", UNIT])
}

/// Write the service and shortcuts for `r` and start or stop the recorder to match.
pub fn apply(r: &Recorder, restart: bool) {
    let _ = std::fs::create_dir_all(buffer_dir(r));
    let _ = std::fs::create_dir_all(gtk::glib::user_config_dir().join("clips"));
    let text = unit_text(r);
    let changed = std::fs::read_to_string(unit_path()).ok().as_deref() != Some(text.as_str());
    if changed {
        let _ = std::fs::create_dir_all(unit_path().parent().unwrap());
        let _ = std::fs::write(unit_path(), &text);
        systemctl(&["daemon-reload"]);
    }
    if r.enabled {
        systemctl(&["enable", UNIT]);
        if (changed && restart) || !is_running() {
            systemctl(&["restart", UNIT]);
        }
    } else {
        systemctl(&["disable", "--now", UNIT]);
    }
    set_shortcuts(r);
}

/// GNOME custom shortcuts that run `clips --save` / `clips --record`; removed when replay is off.
fn set_shortcuts(r: &Recorder) {
    use gtk::gio::prelude::*;
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "clips".into());
    let exe = exe.trim_end_matches(" (deleted)");
    let keys = gtk::gio::Settings::new(KEYS_SCHEMA);
    let mut list: Vec<String> = keys.strv("custom-keybindings").iter().map(|s| s.to_string()).collect();
    for (id, name, arg, binding) in [
        ("clips-save", "Clips: Save Clip", "--save", &r.save_key),
        ("clips-record", "Clips: Start/Stop Recording", "--record", &r.record_key),
    ] {
        let path = format!("{KEY_BASE}{id}/");
        list.retain(|p| p != &path);
        if r.enabled && !binding.is_empty() {
            let s = gtk::gio::Settings::with_path(KEY_SCHEMA, &path);
            let _ = s.set_string("name", name);
            let _ = s.set_string("command", &format!("{exe} {arg}"));
            let _ = s.set_string("binding", binding);
            list.push(path);
        }
    }
    let refs: Vec<&str> = list.iter().map(String::as_str).collect();
    let _ = keys.set_strv("custom-keybindings", refs.as_slice());
    gtk::gio::Settings::sync();
}

/// One request to GPU Screen Recorder's IPC socket; returns the reply's `data` string.
fn request(name: &str, data: serde_json::Value) -> Result<String, String> {
    let mut s = UnixStream::connect(socket_path()).map_err(|_| "Instant Replay isn't running".to_string())?;
    s.set_read_timeout(Some(Duration::from_secs(60))).ok();
    let req = serde_json::json!({"id": 1, "name": name, "data": data});
    writeln!(s, "{req}").map_err(|e| e.to_string())?;
    let mut line = String::new();
    BufReader::new(&s).read_line(&mut line).map_err(|e| e.to_string())?;
    let v: serde_json::Value = serde_json::from_str(&line).map_err(|_| format!("bad reply: {line}"))?;
    let text = v["data"].as_str().unwrap_or_default().to_string();
    if v["result"] == "ok" { Ok(text) } else { Err(text) }
}

/// Move a freshly saved file to `<clips dir>/<game>/<kind>_<date>.mp4` (or the clips dir root).
fn file_clip(r: &Recorder, saved: &str, kind: &str) -> (PathBuf, Option<String>) {
    let game = running_game();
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
        Err(_) => PathBuf::from(saved),
    };
    // Name each track after the apps it came from: the separated apps by name, the rest after what is playing.
    let mut names: Vec<String> = audio_tracks(r).into_iter().map(|(_, name)| name).collect();
    let apart: Vec<String> = r.apart.iter().map(|a| app_label(a)).collect();
    let others: Vec<String> = playing_apps(game.as_deref()).into_iter().filter(|a| !apart.contains(a)).collect();
    names[0] = if others.is_empty() { game.clone().unwrap_or_else(|| "Desktop".into()) } else { others.join(" + ") };
    set_track_names(&dest, &names);
    (dest, game)
}

fn notify(title: &str, body: &str) {
    if std::env::var_os("CLIPS_QUIET").is_some() {
        return eprintln!("notify: {title}: {body}");
    }
    use gtk::glib::{variant::ToVariant, Variant};
    let Ok(bus) = gtk::gio::bus_get_sync(gtk::gio::BusType::Session, gtk::gio::Cancellable::NONE) else { return };
    let call = |method: &str, args: gtk::glib::Variant| {
        bus.call_sync(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
            method,
            Some(&args),
            None,
            gtk::gio::DBusCallFlags::NONE,
            2000,
            gtk::gio::Cancellable::NONE,
        )
    };
    // GNOME hides banners over full-screen games unless they are critical; critical ones never expire on their
    // own, so close it ourselves after a few seconds.
    let hints: std::collections::HashMap<&str, Variant> = [
        ("transient", true.to_variant()),
        ("desktop-entry", "org.local.Clips".to_variant()),
        ("urgency", 2u8.to_variant()),
    ]
    .into();
    let args = ("Clips", 0u32, "org.local.Clips", title, body, Vec::<String>::new(), hints, 3000i32).to_variant();
    let reply = match call("Notify", args) {
        Ok(r) => r,
        Err(e) => return eprintln!("notify: {e}"),
    };
    let id = reply.child_value(0).get::<u32>().unwrap_or(0);
    std::thread::sleep(std::time::Duration::from_secs(3));
    let _ = call("CloseNotification", (id,).to_variant());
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
        eprintln!("refresh: {e}");
    }
}

fn sound(name: &str) {
    if std::env::var_os("CLIPS_QUIET").is_some() {
        return;
    }
    let file = format!("/usr/share/sounds/freedesktop/stereo/{name}.oga");
    let _ = Command::new("pw-play").arg("--volume=1.0").arg(file).spawn();
}

/// `clips --save`: save the replay buffer as a clip.
pub fn save_clip(r: &Recorder) -> i32 {
    // Sound right on the key press; writing a long clip from memory takes a moment.
    sound("camera-shutter");
    match request("save-replay", serde_json::Value::Null) {
        Ok(path) => {
            let (_, game) = file_clip(r, &path, "Clip");
            refresh_app();
            let what = game.unwrap_or_else(|| "Desktop".into());
            let len = if r.seconds % 60 == 0 { format!("{} min", r.seconds / 60) } else { format!("{} s", r.seconds) };
            notify("Clip saved", &format!("{what} · last {len}"));
            0
        }
        Err(e) => {
            sound("dialog-error");
            notify("Couldn't save clip", &format!("{e}. Open Clips → Settings → Recording."));
            1
        }
    }
}

/// `clips --record`: start or stop a full recording next to the replay buffer.
pub fn toggle_record(r: &Recorder) -> i32 {
    let flag = recording_flag();
    if flag.exists() {
        let _ = std::fs::remove_file(&flag);
        match request("stop-replay-recording", serde_json::Value::Null) {
            Ok(path) => {
                sound("complete");
                let (_, game) = file_clip(r, &path, "Recording");
                refresh_app();
                notify("Recording saved", &game.unwrap_or_else(|| "Desktop".into()));
                return 0;
            }
            // GPU Screen Recorder restarted since the flag was written: start a new recording instead.
            Err(_) => {}
        }
    }
    match request("start-replay-recording", serde_json::Value::Null) {
        Ok(_) => {
            let _ = std::fs::write(&flag, b"");
            sound("message");
            notify("Recording started", "Press the shortcut again to stop.");
            0
        }
        Err(e) => {
            sound("dialog-error");
            notify("Couldn't start recording", &format!("{e}. Open Clips → Settings → Recording."));
            1
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Which game is running (for naming clips)

/// Windows helpers that run next to every Proton/Wine game and are never the game itself.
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
        _ => return None,
    })
}

fn steam_app_name(appid: &str) -> Option<String> {
    // Every Steam library, as listed by Steam itself.
    let home = gtk::glib::home_dir();
    let mut libs = vec![];
    for main in [home.join(".steam/steam/steamapps"), home.join(".local/share/Steam/steamapps")] {
        if let Ok(vdf) = std::fs::read_to_string(main.join("libraryfolders.vdf")) {
            libs.extend(vdf.lines().filter_map(|l| {
                let v = l.trim().strip_prefix("\"path\"")?.trim().trim_matches('"');
                Some(PathBuf::from(v.replace("\\\\", "\\")).join("steamapps"))
            }));
        }
        libs.push(main);
    }
    for lib in libs {
        let Ok(text) = std::fs::read_to_string(lib.join(format!("appmanifest_{appid}.acf"))) else { continue };
        let name = text.lines().find_map(|l| {
            let l = l.trim();
            l.strip_prefix("\"name\"").map(|v| v.trim().trim_matches('"').to_string())
        });
        if name.is_some() {
            return name;
        }
    }
    None
}

fn read(path: &Path) -> String {
    std::fs::read(path).map(|b| String::from_utf8_lossy(&b).replace('\0', " ")).unwrap_or_default()
}

/// The game the owner is playing, by looking at this user's processes. The biggest matching
/// process (by memory) wins, which is the game itself rather than its launcher.
pub fn running_game() -> Option<String> {
    let mut best: Option<(u64, String)> = None;
    let uid = std::fs::metadata("/proc/self").map(|m| std::os::unix::fs::MetadataExt::uid(&m)).ok()?;
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let dir = entry.path();
        if std::fs::metadata(&dir).map(|m| std::os::unix::fs::MetadataExt::uid(&m)).ok() != Some(uid) {
            continue;
        }
        let args: Vec<String> = std::fs::read(dir.join("cmdline"))
            .map(|b| b.split(|c| *c == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect())
            .unwrap_or_default();
        let exe = std::fs::read_link(dir.join("exe")).map(|p| p.file_name().unwrap_or_default().to_string_lossy().into_owned()).unwrap_or_default();
        let game = game_from_process(&exe, &args, || read(&dir.join("environ")));
        let Some(game) = game else { continue };
        let rss = read(&dir.join("statm")).split_whitespace().nth(1).and_then(|v| v.parse().ok()).unwrap_or(0u64);
        if best.as_ref().is_none_or(|(r, _)| rss > *r) {
            best = Some((rss, game));
        }
    }
    best.map(|(_, g)| g)
}

fn game_from_process(exe: &str, args: &[String], environ: impl Fn() -> String) -> Option<String> {
    let cmd = args.join(" ");
    let lower = cmd.to_lowercase();
    if exe == "sober" || exe.starts_with("RobloxPlayer") {
        return Some("Roblox".into());
    }
    if exe == "java" && (lower.contains("net.minecraft") || lower.contains("knotclient") || lower.contains("minecraft")) {
        return Some("Minecraft".into());
    }
    if exe == "horizon-client" {
        return Some("Minecraft".into());
    }
    if exe == "dotnet" && cmd.contains("tModLoader") {
        return Some("tModLoader".into());
    }
    if exe.starts_with("osu!") || lower.contains("osu!.appimage") || lower.contains("/osu.appimage") {
        return Some("osu!".into());
    }
    // Wine / Proton games: the Windows exe is in the command line.
    let exe_path = args.iter().find(|w| w.to_lowercase().ends_with(".exe"))?;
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
    let env = environ();
    if let Some(id) = env.split_whitespace().find_map(|v| v.strip_prefix("SteamAppId=")).filter(|id| *id != "0") {
        if let Some(name) = steam_app_name(id) {
            return Some(name);
        }
    }
    // steamapps/common/<Game>/... names the game exactly.
    if let Some(i) = lp.find("steamapps/common/") {
        let rest = &exe_path.replace('\\', "/")[i + "steamapps/common/".len()..];
        if let Some(dir) = rest.split('/').next().filter(|d| !d.is_empty()) {
            return Some(dir.to_string());
        }
    }
    let raw = exe_path.replace('\\', "/");
    let stem = raw.rsplit('/').next()?.trim_end_matches(".exe").trim_end_matches(".EXE");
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

    fn g(exe: &str, args: &[&str]) -> Option<String> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        game_from_process(exe, &args, String::new)
    }

    #[test]
    fn games_from_processes() {
        let fortnite = r"Z:\home\user\Games\Fortnite\FortniteGame\Binaries\Win64\FortniteClient-Win64-Shipping.exe";
        assert_eq!(g("wine64-preloader", &[fortnite, "-epicapp=Fortnite"]).as_deref(), Some("Fortnite"));
        let boot = "/home/user/Games/Fortnite/FortniteGame/Binaries/Win64/FortniteBootstrapper.exe";
        assert_eq!(g("wine64-preloader", &["c:\\windows\\system32\\steam.exe", boot]), None);
        let hk = "/home/user/.local/share/Steam/steamapps/common/Hollow Knight/hollow_knight.exe";
        assert_eq!(g("wine64-preloader", &[hk]).as_deref(), Some("Hollow Knight"));
        let t = "Z:\\home\\user\\.local\\share\\Steam\\steamapps\\common\\Terraria\\Terraria.exe";
        assert_eq!(g("wine64-preloader", &[t]).as_deref(), Some("Terraria"));
        assert_eq!(g("sober", &["sober"]).as_deref(), Some("Roblox"));
        assert_eq!(g("java", &["java", "-cp", "x", "net.minecraft.client.main.Main"]).as_deref(), Some("Minecraft"));
        assert_eq!(g("wine64-preloader", &["C:\\windows\\system32\\explorer.exe", "/desktop"]), None);
        assert_eq!(g("bash", &["bash", "-c", "ls"]), None);
        assert_eq!(g("wine64-preloader", &["Z:\\games\\MyGame\\MyGame-Win64-Shipping.exe"]).as_deref(), Some("MyGame"));
    }
}

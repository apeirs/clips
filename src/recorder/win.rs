//! Windows: Instant Replay runs in a small background process (`clips.exe --recorder`) that sits in
//! the notification area, owns the global shortcuts and keeps the replay buffer (`capture.rs`). The
//! app and `clips --save` / `--record` talk to it over a named pipe. It starts at sign-in.

use super::capture::{Engine, Source};
use super::*;
use std::io::{BufRead, BufReader, Write};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use windows::core::{w, Interface, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Pipes::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::Win32::Graphics::Gdi::*;

const PIPE: &str = r"\\.\pipe\clips-recorder";
const MUTEX: PCWSTR = w!("Local\\clips-recorder");
const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE: PCWSTR = w!("Clips Instant Replay");

const WM_TRAY: u32 = WM_APP + 1;
const WM_RELOAD: u32 = WM_APP + 2;
const WM_QUIT_RECORDER: u32 = WM_APP + 3;
const WM_STATE: u32 = WM_APP + 4;
const HK_SAVE: i32 = 1;
const HK_RECORD: i32 = 2;
const ID_SAVE: u32 = 10;
const ID_RECORD: u32 = 11;
const ID_OPEN: u32 = 12;
const ID_STOP: u32 = 13;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

// ---------------------------------------------------------------------------------------------
// The app's side

pub fn is_running() -> bool {
    unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, MUTEX).map(|h| CloseHandle(h)).is_ok() }
}

/// One request to the recorder process; returns its answer.
fn request(cmd: &str) -> Result<String, String> {
    for _ in 0..100 {
        match std::fs::OpenOptions::new().read(true).write(true).open(PIPE) {
            Ok(mut f) => {
                writeln!(f, "{cmd}").map_err(|e| e.to_string())?;
                let mut line = String::new();
                BufReader::new(&f).read_line(&mut line).map_err(|e| e.to_string())?;
                let line = line.trim_end();
                return match line.split_once(' ').unwrap_or((line, "")) {
                    ("ok", text) => Ok(text.to_string()),
                    (_, text) => Err(text.to_string()),
                };
            }
            // Every pipe instance is busy (another request): try again shortly.
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => return Err("Instant Replay isn't running".into()),
        }
    }
    Err("Instant Replay is busy".into())
}

fn set_autostart(on: bool) {
    unsafe {
        if on {
            let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
            let cmd = wide(&format!("\"{exe}\" --recorder"));
            let bytes = std::slice::from_raw_parts(cmd.as_ptr().cast::<u8>(), cmd.len() * 2);
            let _ = RegSetKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE, REG_SZ.0, Some(bytes.as_ptr().cast()), bytes.len() as u32);
        } else {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE);
        }
    }
}

fn spawn_recorder() {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x8;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe).arg("--recorder").creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP).spawn();
    }
}

/// Start, update or stop the recorder process to match `r`, and start it at sign-in while it's on.
pub fn apply(r: &Recorder, restart: bool) {
    let _ = std::fs::create_dir_all(buffer_dir(r));
    set_autostart(r.enabled);
    if r.enabled {
        if !is_running() {
            spawn_recorder();
        } else if restart {
            let _ = request("reload");
        }
    } else if is_running() {
        let _ = request("quit");
    }
}

/// Stop the recorder process (for an update); a recording in progress is finished and kept.
pub fn stop_recorder() {
    if is_running() {
        let _ = request("quit");
    }
}

/// Is a full recording in progress?
pub fn is_recording() -> bool {
    is_running() && request("status").is_ok_and(|s| s.contains("recording"))
}

/// `clips --save`: save the replay buffer as a clip.
pub fn save_clip(_r: &Recorder) -> i32 {
    match request("save") {
        Ok(p) => {
            println!("{p}");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

/// `clips --record`: start or stop a full recording.
pub fn toggle_record(_r: &Recorder) -> i32 {
    match request("record") {
        Ok(p) => {
            println!("{p}");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

/// Track names live in an NTFS stream on the clip, so they survive moves and renames.
fn names_stream(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(":clips.tracks");
    s.into()
}

pub fn set_track_names(path: &Path, names: &[String]) {
    let _ = std::fs::write(names_stream(path), names.join("\n"));
}

pub fn track_names(path: &Path) -> Vec<String> {
    std::fs::read_to_string(names_stream(path)).map(|s| s.split('\n').map(String::from).collect()).unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// Processes, games and audio sessions

struct Proc {
    pid: u32,
    parent: u32,
    exe: String,
}

fn processes() -> Vec<Proc> {
    let mut out = vec![];
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            let n = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(e.szExeFile.len());
            out.push(Proc { pid: e.th32ProcessID, parent: e.th32ParentProcessID, exe: String::from_utf16_lossy(&e.szExeFile[..n]) });
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    out
}

fn stem(exe: &str) -> &str {
    let name = exe.rsplit(['\\', '/']).next().unwrap_or(exe);
    name.strip_suffix(".exe").or_else(|| name.strip_suffix(".EXE")).unwrap_or(name)
}

/// The main process of a program (by exe name): the one whose parent is not the same program. With
/// several (two instances), the one that has sound open.
pub(super) fn app_root_pid(app: &str) -> Option<u32> {
    let procs = processes();
    let is_app = |p: &Proc| stem(&p.exe).eq_ignore_ascii_case(app);
    let roots: Vec<u32> = procs.iter().filter(|p| is_app(p) && !procs.iter().any(|q| q.pid == p.parent && is_app(q))).map(|p| p.pid).collect();
    if roots.len() > 1 {
        let parent = |pid: u32| procs.iter().find(|p| p.pid == pid).map(|p| p.parent);
        for (pid, _) in sessions() {
            // Walk up from the process with sound to one of the roots.
            let mut at = Some(pid);
            for _ in 0..64 {
                match at {
                    Some(p) if roots.contains(&p) => return Some(p),
                    Some(p) if p != 0 => at = parent(p).filter(|q| *q != p),
                    _ => break,
                }
            }
        }
    }
    roots.first().copied()
}

/// The processes a desktop track mixes when several apps are apart: each one with sound open that isn't
/// part of one of those apps (or of a process already in the list, whose capture includes its children).
pub(super) fn desktop_pids(except: &[String]) -> Vec<u32> {
    let procs = processes();
    let up = |pid: u32| {
        let mut line = vec![pid];
        while let Some(p) = procs.iter().find(|p| p.pid == *line.last().unwrap()).map(|p| p.parent) {
            if p == 0 || line.contains(&p) || line.len() > 64 {
                break;
            }
            line.push(p);
        }
        line
    };
    let apart = |pid: u32| procs.iter().any(|p| p.pid == pid && except.iter().any(|a| stem(&p.exe).eq_ignore_ascii_case(a)));
    let mut pids: Vec<u32> = sessions().into_iter().map(|(pid, _)| pid).filter(|pid| !up(*pid).into_iter().any(apart)).collect();
    pids.sort_unstable();
    pids.dedup();
    let all = pids.clone();
    pids.retain(|pid| !up(*pid).into_iter().skip(1).any(|a| all.contains(&a)));
    pids
}

fn process_path(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut n = buf.len() as u32;
        let r = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut n);
        let _ = CloseHandle(h);
        r.ok()?;
        Some(String::from_utf16_lossy(&buf[..n as usize]))
    }
}

/// Programs that fill the screen but aren't games.
const NOT_GAMES: &[&str] = &[
    "chrome", "msedge", "firefox", "brave", "opera", "vivaldi", "arc", "vlc", "mpv", "mpc-hc64", "potplayermini64", "explorer",
    "applicationframehost", "clips", "discord", "spotify", "obs64", "powerpnt", "winword", "excel", "code", "devenv",
    "windowsterminal", "searchhost", "startmenuexperiencehost", "shellexperiencehost", "lockapp", "textinputhost", "steamwebhelper",
    "teams", "ms-teams", "zoom", "slack", "photos", "microsoft.media.player", "video.ui", "netflix",
];

/// Paths that are games for sure: Steam, Epic, Riot, Xbox, GOG, Ubisoft and EA libraries, and known exes.
fn is_game_path(path: &str) -> bool {
    let lp = path.to_lowercase().replace('\\', "/");
    known_exe(stem(&lp)).is_some()
        || ["steamapps/common/", "/epic games/", "/riot games/", "/xboxgames/", "/gog galaxy/games/", "/gog games/", "/ubisoft game launcher/games/", "/ea games/", "/battle.net/games/", "/games/"]
            .iter()
            .any(|d| lp.contains(d))
}

fn window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// Does the window cover its whole monitor (full screen or borderless)?
fn fills_screen(hwnd: HWND) -> bool {
    unsafe {
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_err() {
            return false;
        }
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return false;
        }
        let m = mi.rcMonitor;
        r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom
    }
}

fn game_of(path: &str, title: &str, full_screen: bool) -> Option<String> {
    let s = stem(path).to_lowercase();
    if (s == "javaw" || s == "java") && title.contains("Minecraft") {
        return Some("Minecraft".into());
    }
    if NOT_GAMES.contains(&s.as_str()) {
        return None;
    }
    if is_game_path(path) || full_screen {
        return game_from_exe_path(path, || None);
    }
    None
}

/// The game being played: the program in front if it is one, else a game that is running.
pub fn running_game() -> Option<String> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if !hwnd.0.is_null() {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if let Some(path) = process_path(pid) {
                if let Some(g) = game_of(&path, &window_title(hwnd), fills_screen(hwnd)) {
                    return Some(g);
                }
            }
        }
    }
    processes().iter().filter_map(|p| process_path(p.pid)).find(|path| is_game_path(path)).and_then(|path| game_from_exe_path(&path, || None))
}

/// Audio sessions on every active output device: (process id, playing now).
fn sessions() -> Vec<(u32, bool)> {
    let mut out = vec![];
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else { return out };
        let Ok(devices) = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else { return out };
        for d in 0..devices.GetCount().unwrap_or(0) {
            let Ok(dev) = devices.Item(d) else { continue };
            let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
            let Ok(list) = mgr.GetSessionEnumerator() else { continue };
            for i in 0..list.GetCount().unwrap_or(0) {
                let Ok(c) = list.GetSession(i) else { continue };
                let Ok(c2) = c.cast::<IAudioSessionControl2>() else { continue };
                let pid = c2.GetProcessId().unwrap_or(0);
                let state = c.GetState().unwrap_or(AudioSessionStateExpired);
                if pid != 0 && pid != std::process::id() && state != AudioSessionStateExpired {
                    out.push((pid, state == AudioSessionStateActive));
                }
            }
        }
    }
    out
}

/// The program a process belongs to: the root of its tree with the same exe (browser tabs, Discord).
fn program_of(pid: u32, procs: &[Proc]) -> Option<String> {
    let p = procs.iter().find(|p| p.pid == pid)?;
    Some(stem(&p.exe).to_string())
}

/// Apps whose sound is playing right now, named for people; the game first.
pub fn playing_apps(game: Option<&str>) -> Vec<String> {
    let procs = processes();
    let mut apps: Vec<String> = vec![];
    for (pid, active) in sessions() {
        if !active {
            continue;
        }
        let is_game = process_path(pid).is_some_and(|p| game.is_some() && game_from_exe_path(&p, || None).as_deref() == game);
        let name = if is_game { game.unwrap().to_string() } else { program_of(pid, &procs).map(|s| app_label(&s)).unwrap_or_default() };
        if !name.is_empty() && !name.eq_ignore_ascii_case("clips") && !apps.contains(&name) {
            apps.push(name);
        }
    }
    if let Some(i) = game.and_then(|g| apps.iter().position(|a| a == g)) {
        let g = apps.remove(i);
        apps.insert(0, g);
    }
    apps
}

/// Programs that have sound open (playing or not), by exe name, to pick for their own track.
pub fn audio_apps() -> Vec<String> {
    let procs = processes();
    let mut apps: Vec<String> = vec![];
    for (pid, _) in sessions() {
        if let Some(name) = program_of(pid, &procs) {
            if !name.eq_ignore_ascii_case("clips") && !apps.iter().any(|a| a.eq_ignore_ascii_case(&name)) {
                apps.push(name);
            }
        }
    }
    apps
}

// ---------------------------------------------------------------------------------------------
// The recorder process

struct Service {
    settings: Recorder,
    engine: Option<Engine>,
    recording: Option<PathBuf>,
    status: String,
}

static SERVICE: OnceLock<Mutex<Service>> = OnceLock::new();
static HWND_MAIN: AtomicIsize = AtomicIsize::new(0);
/// Saves and recordings one at a time.
static WORK: Mutex<()> = Mutex::new(());

fn service() -> std::sync::MutexGuard<'static, Service> {
    SERVICE.get().unwrap().lock().unwrap_or_else(|e| e.into_inner())
}

fn post(msg: u32) {
    let h = HWND_MAIN.load(Ordering::Relaxed);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(h as *mut _)), msg, WPARAM(0), LPARAM(0));
        }
    }
}

fn sources(r: &Recorder) -> Vec<Source> {
    let mut v = vec![Source::Desktop { except: r.apart.clone() }];
    v.extend(r.apart.iter().map(|a| Source::App(a.clone())));
    if r.mic {
        v.push(Source::Mic);
    }
    v
}

fn start_engine(r: &Recorder) -> (Option<Engine>, String) {
    match Engine::start(sources(r), r.seconds, r.fps, r.kbps()) {
        Ok(e) => {
            let enc = e.encoder().unwrap_or_default();
            (Some(e), format!("Instant Replay is on · {enc}"))
        }
        Err(e) => (None, format!("Can't record the screen: {e}")),
    }
}

/// Short sounds made here, so nothing depends on files that may not exist.
fn wav(kind: u8) -> &'static [u8] {
    static SOUNDS: OnceLock<Vec<Vec<u8>>> = OnceLock::new();
    let all = SOUNDS.get_or_init(|| {
        let rate = 44_100u32;
        let make = |samples: Vec<f32>| {
            let mut v = Vec::with_capacity(44 + samples.len() * 2);
            let data = (samples.len() * 2) as u32;
            v.extend(b"RIFF");
            v.extend((36 + data).to_le_bytes());
            v.extend(b"WAVEfmt ");
            v.extend(16u32.to_le_bytes());
            v.extend(1u16.to_le_bytes());
            v.extend(1u16.to_le_bytes());
            v.extend(rate.to_le_bytes());
            v.extend((rate * 2).to_le_bytes());
            v.extend(2u16.to_le_bytes());
            v.extend(16u16.to_le_bytes());
            v.extend(b"data");
            v.extend(data.to_le_bytes());
            for s in samples {
                v.extend(((s.clamp(-1.0, 1.0) * 32000.0) as i16).to_le_bytes());
            }
            v
        };
        let tone = |notes: &[(f32, f32)]| {
            let mut out = vec![];
            for (freq, secs) in notes {
                let n = (rate as f32 * secs) as usize;
                for i in 0..n {
                    let t = i as f32 / rate as f32;
                    let env = (t * 200.0).min(1.0) * (-(t / secs) * 4.0).exp();
                    out.push(0.5 * env * (std::f32::consts::TAU * freq * t).sin());
                }
            }
            out
        };
        // A camera shutter: two filtered clicks of noise.
        let mut seed = 12345u32;
        let mut shutter = vec![0f32; (rate as f32 * 0.16) as usize];
        let mut lp = 0f32;
        for (i, s) in shutter.iter_mut().enumerate() {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let noise = (seed >> 16) as f32 / 32768.0 - 1.0;
            lp += 0.35 * (noise - lp);
            let t = i as f32 / rate as f32;
            let click = |at: f32| if t >= at { (-(t - at) * 90.0).exp() } else { 0.0 };
            *s = lp * (click(0.0) + 0.8 * click(0.07)) * 0.9;
        }
        vec![make(shutter), make(tone(&[(784.0, 0.09), (1046.5, 0.14)])), make(tone(&[(1046.5, 0.09), (784.0, 0.16)])), make(tone(&[(220.0, 0.25)]))]
    });
    &all[kind as usize]
}

const SOUND_SAVE: u8 = 0;
const SOUND_START: u8 = 1;
const SOUND_STOP: u8 = 2;
const SOUND_ERROR: u8 = 3;

fn sound(kind: u8) {
    if std::env::var_os("CLIPS_QUIET").is_some() {
        return;
    }
    let data = wav(kind);
    unsafe {
        let _ = PlaySoundW(PCWSTR(data.as_ptr().cast()), None, SND_MEMORY | SND_ASYNC | SND_NODEFAULT);
    }
}

fn copy_wide<const N: usize>(dst: &mut [u16; N], s: &str) {
    let w: Vec<u16> = s.encode_utf16().take(N - 1).collect();
    dst[..w.len()].copy_from_slice(&w);
    dst[w.len()] = 0;
}

fn tray_data(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: 1, ..Default::default() };
    nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    nid
}

fn notify(title: &str, body: &str) {
    if std::env::var_os("CLIPS_QUIET").is_some() {
        return eprintln!("notify: {title}: {body}");
    }
    let h = HWND_MAIN.load(Ordering::Relaxed);
    if h == 0 {
        return;
    }
    let mut nid = tray_data(HWND(h as *mut _));
    nid.uFlags = NIF_INFO;
    copy_wide(&mut nid.szInfoTitle, title);
    copy_wide(&mut nid.szInfo, body);
    nid.dwInfoFlags = NIIF_USER | NIIF_LARGE_ICON | NIIF_NOSOUND;
    nid.hBalloonIcon = app_icon(true);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

fn app_icon(large: bool) -> HICON {
    unsafe {
        let size = if large { 32 } else { GetSystemMetrics(SM_CXSMICON) };
        let module = GetModuleHandleW(None).ok();
        LoadImageW(module.map(|m| HINSTANCE(m.0)), PCWSTR(1 as _), IMAGE_ICON, size, size, LR_DEFAULTCOLOR)
            .map(|h| HICON(h.0))
            .or_else(|_| LoadIconW(None, IDI_APPLICATION))
            .unwrap_or_default()
    }
}

fn key_label(accel: &str) -> String {
    let mut out = vec![];
    let mut rest = accel;
    while let Some(s) = rest.strip_prefix('<') {
        let Some((m, r)) = s.split_once('>') else { break };
        out.push(match m.to_lowercase().as_str() {
            "control" | "ctrl" | "primary" => "Ctrl".to_string(),
            "super" | "meta" => "Win".to_string(),
            m => {
                let mut c = m.chars();
                c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
            }
        });
        rest = r;
    }
    out.push(rest.replace('_', " "));
    out.join("+")
}

fn update_tray(hwnd: HWND, add: bool) {
    let s = service();
    let mut nid = tray_data(hwnd);
    nid.uFlags = NIF_ICON | NIF_TIP | NIF_MESSAGE | NIF_SHOWTIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = app_icon(false);
    let tip = if s.recording.is_some() {
        format!("Clips · Recording ({} stops)", key_label(&s.settings.record_key))
    } else if s.engine.is_some() {
        format!("Clips · Instant Replay is on ({} saves a clip)", key_label(&s.settings.save_key))
    } else {
        format!("Clips · {}", s.status)
    };
    copy_wide(&mut nid.szTip, &tip);
    unsafe {
        if add {
            let _ = Shell_NotifyIconW(NIM_ADD, &nid);
            let _ = Shell_NotifyIconW(NIM_SETVERSION, &nid);
        } else {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }
}

fn register_keys(hwnd: HWND, r: &Recorder) -> Vec<String> {
    let mut taken = vec![];
    unsafe {
        let _ = UnregisterHotKey(Some(hwnd), HK_SAVE);
        let _ = UnregisterHotKey(Some(hwnd), HK_RECORD);
        for (id, accel) in [(HK_SAVE, &r.save_key), (HK_RECORD, &r.record_key)] {
            if accel.is_empty() {
                continue;
            }
            match win_hotkey(accel) {
                Some((mods, vk)) if RegisterHotKey(Some(hwnd), id, HOT_KEY_MODIFIERS(mods) | MOD_NOREPEAT, vk).is_ok() => {}
                _ => taken.push(key_label(accel)),
            }
        }
    }
    taken
}

fn save_now() -> Result<PathBuf, String> {
    let _work = WORK.lock().unwrap_or_else(|e| e.into_inner());
    sound(SOUND_SAVE);
    let r = service().settings.clone();
    let _ = std::fs::create_dir_all(buffer_dir(&r));
    let tmp = buffer_dir(&r).join(format!("clip-{}.mp4", chrono::Local::now().format("%Y%m%d-%H%M%S%3f")));
    // Which game it is, from the moment of the key press.
    let game = running_game();
    let res = {
        let s = service();
        match &s.engine {
            Some(e) => e.save(&tmp, r.seconds),
            None => Err(s.status.clone()),
        }
    };
    match res {
        Ok(secs) => {
            let (path, game) = file_clip(&r, &tmp, "Clip", game);
            refresh_app();
            // Shorter than set when replay only just started.
            let length = if secs < r.seconds as f64 - 1.0 { format!("{} s", secs.round()) } else { clip_length(&r) };
            notify("Clip saved", &format!("{} · last {length}", game.unwrap_or_else(|| "Desktop".into())));
            Ok(path)
        }
        Err(e) => {
            sound(SOUND_ERROR);
            notify("Couldn't save clip", &e);
            Err(e)
        }
    }
}

fn record_now() -> Result<String, String> {
    let _work = WORK.lock().unwrap_or_else(|e| e.into_inner());
    let r = service().settings.clone();
    let recording = service().recording.clone();
    let res = if recording.is_some() {
        let game = running_game();
        let res = service().engine.as_ref().map(|e| e.stop_recording()).unwrap_or_else(|| Err("Not recording".into()));
        service().recording = None;
        res.map(|tmp| {
            sound(SOUND_STOP);
            let (path, game) = file_clip(&r, &tmp, "Recording", game);
            refresh_app();
            notify("Recording saved", &game.unwrap_or_else(|| "Desktop".into()));
            path.display().to_string()
        })
    } else {
        let _ = std::fs::create_dir_all(buffer_dir(&r));
        let tmp = buffer_dir(&r).join(format!("recording-{}.mp4", chrono::Local::now().format("%Y%m%d-%H%M%S%3f")));
        let res = {
            let s = service();
            match &s.engine {
                Some(e) => e.start_recording(&tmp),
                None => Err(s.status.clone()),
            }
        };
        res.map(|_| {
            service().recording = Some(tmp);
            sound(SOUND_START);
            notify("Recording started", &format!("Press {} again to stop.", key_label(&r.record_key)));
            "recording".to_string()
        })
    };
    if let Err(e) = &res {
        sound(SOUND_ERROR);
        notify("Couldn't record", e);
    }
    post(WM_STATE);
    res
}

fn reload(hwnd: HWND) {
    let r = crate::library::Store::load().recorder;
    if !r.enabled {
        post(WM_QUIT_RECORDER);
        return;
    }
    let old = service().settings.clone();
    let restart = old.seconds != r.seconds || old.fps != r.fps || old.quality != r.quality || old.mic != r.mic || old.apart != r.apart;
    let taken = register_keys(hwnd, &r);
    if restart && service().recording.is_none() {
        let engine = service().engine.take();
        if let Some(e) = engine {
            e.stop();
        }
        let (engine, status) = start_engine(&r);
        let mut s = service();
        s.engine = engine;
        s.status = status;
    }
    service().settings = r;
    update_tray(hwnd, false);
    if !taken.is_empty() {
        notify("Shortcut taken", &format!("{} is used by another app. Pick another in Clips → Settings → Recording.", taken.join(", ")));
    }
}

fn open_clips() {
    use std::os::windows::process::CommandExt;
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe).creation_flags(0x8).spawn();
    }
}

fn show_menu(hwnd: HWND) {
    let (recording, save_key, record_key) = {
        let s = service();
        (s.recording.is_some(), key_label(&s.settings.save_key), key_label(&s.settings.record_key))
    };
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let item = |id: u32, text: &str| {
            let t = wide(text);
            let _ = AppendMenuW(menu, MF_STRING, id as usize, PCWSTR(t.as_ptr()));
        };
        item(ID_SAVE, &format!("Save Clip\t{save_key}"));
        item(ID_RECORD, &format!("{}\t{record_key}", if recording { "Stop Recording" } else { "Start Recording" }));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        item(ID_OPEN, "Open Clips");
        item(ID_STOP, "Stop Instant Replay");
        let _ = SetMenuDefaultItem(menu, ID_OPEN, 0);
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, None, hwnd, None);
        let _ = DestroyMenu(menu);
        match cmd.0 as u32 {
            ID_SAVE => {
                std::thread::spawn(|| {
                    let _ = save_now();
                });
            }
            ID_RECORD => {
                std::thread::spawn(|| {
                    let _ = record_now();
                });
            }
            ID_OPEN => open_clips(),
            ID_STOP => post(WM_QUIT_RECORDER),
            _ => {}
        }
    }
}

static TASKBAR_CREATED: OnceLock<u32> = OnceLock::new();

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_HOTKEY => {
            match wp.0 as i32 {
                HK_SAVE => {
                    std::thread::spawn(|| {
                        let _ = save_now();
                    });
                }
                HK_RECORD => {
                    std::thread::spawn(|| {
                        let _ = record_now();
                    });
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_TRAY => {
            match (lp.0 & 0xffff) as u32 {
                WM_CONTEXTMENU | WM_RBUTTONUP => show_menu(hwnd),
                // NIN_SELECT, NIN_KEYSELECT
                0x400 | 0x401 => open_clips(),
                _ => {}
            }
            LRESULT(0)
        }
        WM_RELOAD => {
            reload(hwnd);
            LRESULT(0)
        }
        WM_STATE => {
            update_tray(hwnd, false);
            LRESULT(0)
        }
        WM_QUIT_RECORDER | WM_CLOSE | WM_ENDSESSION => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            let nid = tray_data(hwnd);
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            PostQuitMessage(0);
            LRESULT(0)
        }
        m if Some(&m) == TASKBAR_CREATED.get() => {
            // Explorer restarted: put the icon back.
            update_tray(hwnd, true);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

fn handle_client(pipe: HANDLE) {
    unsafe {
        let mut buf = [0u8; 512];
        let mut n = 0u32;
        let cmd = if ReadFile(pipe, Some(&mut buf), Some(&mut n), None).is_ok() { String::from_utf8_lossy(&buf[..n as usize]).trim().to_string() } else { String::new() };
        let reply = match cmd.as_str() {
            "save" => save_now().map(|p| p.display().to_string()),
            "record" => record_now(),
            "reload" => {
                post(WM_RELOAD);
                Ok(String::new())
            }
            "quit" => {
                post(WM_QUIT_RECORDER);
                Ok(String::new())
            }
            "status" => {
                let s = service();
                Ok(format!("{}{}", s.status, if s.recording.is_some() { " · recording" } else { "" }))
            }
            c => Err(format!("unknown request {c:?}")),
        };
        let line = match reply {
            Ok(t) => format!("ok {t}\n"),
            Err(e) => format!("err {}\n", e.replace('\n', " ")),
        };
        let mut w = 0u32;
        let _ = WriteFile(pipe, Some(line.as_bytes()), Some(&mut w), None);
        let _ = FlushFileBuffers(pipe);
        let _ = DisconnectNamedPipe(pipe);
        let _ = CloseHandle(pipe);
    }
}

fn serve_pipe() {
    let name = wide(PIPE);
    loop {
        let pipe = unsafe {
            CreateNamedPipeW(
                PCWSTR(name.as_ptr()),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                4096,
                4096,
                0,
                None,
            )
        };
        if pipe.is_invalid() {
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        let connected = unsafe { ConnectNamedPipe(pipe, None) }.is_ok() || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;
        if !connected {
            unsafe {
                let _ = CloseHandle(pipe);
            }
            continue;
        }
        let p = pipe.0 as isize;
        std::thread::spawn(move || handle_client(HANDLE(p as *mut _)));
    }
}

/// `clips --recorder`: the background process. Returns when Instant Replay is turned off.
pub fn run_recorder() -> i32 {
    unsafe {
        let mutex = CreateMutexW(None, true, MUTEX);
        if mutex.is_err() || GetLastError() == ERROR_ALREADY_EXISTS {
            return 0;
        }
        let r = crate::library::Store::load().recorder;
        if !r.enabled {
            set_autostart(false);
            return 0;
        }
        let _ = gstreamer::init();
        let _ = SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS);
        let _ = std::fs::create_dir_all(buffer_dir(&r));
        // Leftovers from a crash mid-save.
        if let Ok(entries) = std::fs::read_dir(buffer_dir(&r)) {
            for e in entries.flatten() {
                let _ = std::fs::remove_file(e.path());
            }
        }
        let (engine, status) = start_engine(&r);
        let failed = engine.is_none().then(|| status.clone());
        let _ = SERVICE.set(Mutex::new(Service { settings: r.clone(), engine, recording: None, status }));

        let module = GetModuleHandleW(None).unwrap_or_default();
        let class = w!("ClipsRecorder");
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: module.into(), lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc);
        let Ok(hwnd) = CreateWindowExW(WINDOW_EX_STYLE(0), class, w!("Clips Instant Replay"), WS_OVERLAPPED, 0, 0, 0, 0, None, None, Some(module.into()), None) else {
            return 1;
        };
        HWND_MAIN.store(hwnd.0 as isize, Ordering::Relaxed);
        let _ = TASKBAR_CREATED.set(RegisterWindowMessageW(w!("TaskbarCreated")));
        update_tray(hwnd, true);
        let taken = register_keys(hwnd, &r);
        std::thread::spawn(serve_pipe);
        if let Some(e) = failed {
            notify("Instant Replay can't record", &e);
        } else if !taken.is_empty() {
            notify("Shortcut taken", &format!("{} is used by another app. Pick another in Clips → Settings → Recording.", taken.join(", ")));
        }
        refresh_app();

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let engine = service().engine.take();
        if service().recording.take().is_some() {
            if let Some(e) = &engine {
                if let Ok(tmp) = e.stop_recording() {
                    let r = service().settings.clone();
                    file_clip(&r, &tmp, "Recording", running_game());
                }
            }
        }
        if let Some(e) = engine {
            e.stop();
        }
        let _ = ReleaseMutex(mutex.unwrap());
        refresh_app();
        0
    }
}

//! Updates from the GitHub releases. Clips checks when it opens (Settings can turn that off) and
//! downloads a newer version in the background. Linux: the new program replaces this one at once and
//! runs from the next start. Windows: the installer runs silently the next time Clips opens, or right
//! away from "Restart". A portable copy only says that there is a new version.

use std::path::{Path, PathBuf};
use std::process::Command;

pub const RELEASES: &str = "https://github.com/apeirs/clips/releases/latest";
const LATEST_API: &str = "https://api.github.com/repos/apeirs/clips/releases/latest";

/// This version. `CLIPS_UPDATE_FROM` pretends to be an older one (tests).
pub fn current() -> String {
    std::env::var("CLIPS_UPDATE_FROM").unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_string())
}

fn parse(v: &str) -> Option<(u32, u32, u32)> {
    let mut it = v.trim().trim_start_matches('v').split(['.', '-', '+']);
    Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?, it.next().and_then(|p| p.parse().ok()).unwrap_or(0)))
}

/// Is `latest` a newer version than `current`?
pub fn newer(latest: &str, current: &str) -> bool {
    matches!((parse(latest), parse(current)), (Some(a), Some(b)) if a > b)
}

/// The release file this build updates from.
fn asset_name(version: &str) -> String {
    if cfg!(windows) {
        format!("Clips-{version}-windows-{}-setup.exe", if cfg!(target_arch = "aarch64") { "arm64" } else { "x64" })
    } else {
        format!("clips-{version}-linux-{}.tar.gz", std::env::consts::ARCH)
    }
}

/// How this copy of Clips can be updated.
#[derive(Debug, PartialEq)]
pub enum Kind {
    /// Windows, installed by the installer: run the new installer.
    Installer(PathBuf),
    /// Linux, a program file Clips may replace.
    Binary(PathBuf),
    /// A portable copy, a build tree or a system package: only tell.
    Manual,
}

pub fn kind() -> Kind {
    let Ok(exe) = std::env::current_exe() else { return Kind::Manual };
    // Canonical only for this test: on Windows it is a \\?\ path, which PowerShell and installers don't take.
    let dev = std::fs::canonicalize(&exe).unwrap_or(exe.clone()).components().any(|c| c.as_os_str() == "target");
    if dev && std::env::var_os("CLIPS_UPDATE_FROM").is_none() {
        return Kind::Manual;
    }
    if cfg!(windows) {
        // The installer puts clips.exe in %LOCALAPPDATA%\Programs\Clips\bin, its uninstaller one up.
        return match exe.parent().and_then(Path::parent) {
            Some(app) if app.join("unins000.exe").exists() => Kind::Installer(app.to_path_buf()),
            _ => Kind::Manual,
        };
    }
    let dir = exe.parent().map(Path::to_path_buf).unwrap_or_default();
    let writable = !dir.starts_with("/usr") && !dir.starts_with("/app") && tempfile_in(&dir).is_some();
    if writable { Kind::Binary(exe) } else { Kind::Manual }
}

fn tempfile_in(dir: &Path) -> Option<()> {
    let p = dir.join(format!(".clips-write-test-{}", std::process::id()));
    std::fs::write(&p, b"").ok()?;
    std::fs::remove_file(&p).ok()
}

fn curl() -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Windows 10 1803 and newer ship curl.
        let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let mut c = Command::new(root.join("System32").join("curl.exe"));
        c.creation_flags(0x0800_0000); // no console window
        c
    }
    #[cfg(not(windows))]
    Command::new("curl")
}

fn fetch(url: &str) -> Result<Vec<u8>, String> {
    let mut c = curl();
    c.args(["-fsSL", "--max-time", "20", "-H", "User-Agent: Clips-updater", "-H", "Accept: application/vnd.github+json", url]);
    // CI: shared runner addresses hit GitHub's limit for anonymous requests.
    if let Ok(token) = std::env::var("CLIPS_GITHUB_TOKEN") {
        c.arg("-H").arg(format!("Authorization: Bearer {token}"));
    }
    let out = c.output().map_err(|e| format!("curl: {e}"))?;
    if !out.status.success() {
        return Err(format!("GitHub didn't answer ({})", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(out.stdout)
}

fn download(url: &str, to: &Path) -> Result<(), String> {
    let part = to.with_extension("part");
    let out = curl().args(["-fsSL", "--max-time", "900", "-H", "User-Agent: Clips-updater", "-o"]).arg(&part).arg(url).output().map_err(|e| format!("curl: {e}"))?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&part);
        return Err(format!("Download failed ({})", String::from_utf8_lossy(&out.stderr).trim()));
    }
    std::fs::rename(&part, to).map_err(|e| e.to_string())
}

#[derive(Debug, Clone)]
pub struct Release {
    pub version: String,
    /// The file for this platform: name and download address.
    pub asset: Option<(String, String)>,
}

/// The latest release, if it is newer than this version.
pub fn check() -> Result<Option<Release>, String> {
    let json: serde_json::Value = serde_json::from_slice(&fetch(LATEST_API)?).map_err(|e| e.to_string())?;
    parse_release(&json, &current())
}

fn parse_release(json: &serde_json::Value, current: &str) -> Result<Option<Release>, String> {
    let tag = json["tag_name"].as_str().ok_or("No release found")?;
    let version = tag.trim_start_matches('v').to_string();
    if !newer(&version, current) {
        return Ok(None);
    }
    let name = asset_name(&version);
    let asset = json["assets"].as_array().into_iter().flatten().find(|a| a["name"].as_str() == Some(name.as_str())).and_then(|a| Some((name.clone(), a["browser_download_url"].as_str()?.to_string())));
    Ok(Some(Release { version, asset }))
}

fn updates_dir() -> PathBuf {
    crate::platform::cache_dir().join("updates")
}

/// What `prepare` did.
#[derive(Debug)]
pub enum Prepared {
    /// Linux: the new version is in place and runs from the next start.
    Installed(String),
    /// Windows: the installer is downloaded and runs at the next start (or `install_now`).
    Ready(String),
    /// Can't update this copy itself; the release page has it.
    Manual(String),
}

/// Download (and on Linux install) a newer release.
pub fn prepare(r: &Release) -> Result<Prepared, String> {
    let kind = kind();
    let Some((name, url)) = r.asset.clone().filter(|_| kind != Kind::Manual) else { return Ok(Prepared::Manual(r.version.clone())) };
    let dir = updates_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let file = dir.join(&name);
    if !file.exists() {
        download(&url, &file)?;
    }
    match kind {
        Kind::Binary(exe) => {
            let unpack = dir.join(format!("clips-{}", r.version));
            let _ = std::fs::remove_dir_all(&unpack);
            std::fs::create_dir_all(&unpack).map_err(|e| e.to_string())?;
            let ok = Command::new("tar").arg("-xzf").arg(&file).arg("-C").arg(&unpack).status().is_ok_and(|s| s.success());
            // The archive holds clips-<version>/clips (with install.sh and the launcher files).
            let new = unpack.join(format!("clips-{}", r.version)).join("clips");
            if !ok || !new.exists() {
                let _ = std::fs::remove_file(&file);
                return Err("The downloaded update is damaged".into());
            }
            // Only take a program that runs here and is the version it claims (libraries on this system).
            let says = Command::new(&new).arg("--version").output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
            if says != format!("Clips {}", r.version) {
                return Err(format!("The new version doesn't run on this system ({})", if says.is_empty() { "no answer" } else { &says }));
            }
            // Replace in one step: the running program keeps its old file until it exits.
            let staged = exe.with_file_name(".clips-update");
            std::fs::copy(&new, &staged).map_err(|e| e.to_string())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755));
            }
            std::fs::rename(&staged, &exe).map_err(|e| e.to_string())?;
            let _ = std::fs::remove_dir_all(&unpack);
            let _ = std::fs::remove_file(&file);
            Ok(Prepared::Installed(r.version.clone()))
        }
        _ => Ok(Prepared::Ready(r.version.clone())),
    }
}

/// A downloaded installer newer than this version, if any (Windows).
#[cfg(windows)]
pub fn pending() -> Option<PathBuf> {
    let entries = std::fs::read_dir(updates_dir()).ok()?;
    let mut best: Option<(String, PathBuf)> = None;
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let Some(v) = name.strip_prefix("Clips-").and_then(|n| n.split("-windows-").next()).map(str::to_string) else { continue };
        if !name.ends_with("-setup.exe") {
            continue;
        }
        if newer(&v, &current()) && best.as_ref().is_none_or(|(b, _)| newer(&v, b)) {
            best = Some((v, e.path()));
        } else {
            // Already installed or older: clean up.
            let _ = std::fs::remove_file(e.path());
        }
    }
    best.map(|(_, p)| p)
}

/// Windows: install `installer` once this process has exited, then start Clips again if `reopen`.
/// The recorder is asked to stop first (a recording in progress is finished and kept).
#[cfg(windows)]
pub fn install_and_exit(installer: &Path, reopen: bool) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let Kind::Installer(app) = kind() else { return Err("This copy of Clips can't update itself".into()) };
    crate::recorder::stop_recorder();
    // Taken: a second start while this runs doesn't start it again (still an .exe, so it can run).
    let running = installer.with_extension("installing.exe");
    let q = |p: &Path| p.display().to_string().replace('\'', "''");
    let log = installer.with_file_name("install.log");
    let script = format!(
        "& {{ Wait-Process -Id {pid} -Timeout 30 -ErrorAction SilentlyContinue; \
         $app = '{app}'; \
         for ($i = 0; $i -lt 120 -and (Get-Process clips -ErrorAction SilentlyContinue | Where-Object {{ $_.Path -like \"$app\\*\" }}); $i++) {{ Start-Sleep -Milliseconds 250 }}; \
         Get-Process clips, gdbus -ErrorAction SilentlyContinue | Where-Object {{ $_.Path -like \"$app\\*\" }} | Stop-Process -Force; \
         (Start-Process -PassThru '{setup}' -ArgumentList '{quiet}', '/SUPPRESSMSGBOXES', '/NORESTART', '/CURRENTUSER', '/CLOSEAPPLICATIONS').WaitForExit(); \
         Remove-Item -Force '{setup}' -ErrorAction SilentlyContinue; \
         {reopen} }} *> '{log}'",
        pid = std::process::id(),
        app = q(&app),
        setup = q(&running),
        // Opening again: show the installer's progress. Closing: stay out of sight.
        quiet = if reopen { "/SILENT" } else { "/VERYSILENT" },
        reopen = if reopen { format!("Start-Process '{}'", q(&app.join("bin").join("clips.exe"))) } else { String::new() },
        log = q(&log),
    );
    // Encoded, so no quote in a path can break the command line.
    let encoded = gtk::glib::base64_encode(&script.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>());
    let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    Command::new(root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand", encoded.as_str()])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .env_remove("CLIPS_UPDATE_FROM")
        .spawn()
        .map_err(|e| e.to_string())?;
    // The helper waits for this process to exit before it uses the file.
    std::fs::rename(installer, &running).map_err(|e| e.to_string())
}

/// Check for updates when Clips opens? Not when turned off, nor in test runs (unless they test this).
pub fn automatic(store: &crate::library::Store) -> bool {
    !store.manual_updates && (std::env::var_os("CLIPS_SHOT").is_none() || std::env::var_os("CLIPS_UPDATE_FROM").is_some())
}

/// Windows, before the window opens: install an update downloaded last time. True when Clips
/// should exit now (the installer runs and opens Clips again).
#[cfg(windows)]
pub fn install_pending(store: &crate::library::Store) -> bool {
    use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    // Only for the first window: a second start just shows the open one.
    let first = unsafe { windows::Win32::System::Threading::CreateMutexW(None, false, windows::core::w!("Local\\clips-window")) }
        .is_ok_and(|_| unsafe { GetLastError() } != ERROR_ALREADY_EXISTS);
    if !first || !automatic(store) || crate::recorder::is_recording() {
        return false;
    }
    let Some(setup) = pending() else { return false };
    match install_and_exit(&setup, true) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("update: {e}");
            false
        }
    }
}

/// Linux: start the new version once this process is gone (else it would hand over to this window).
pub fn relaunch() {
    let Ok(exe) = std::env::current_exe() else { return };
    // The file was replaced, so Linux names the running one "… (deleted)".
    let exe = PathBuf::from(exe.to_string_lossy().trim_end_matches(" (deleted)"));
    let _ = Command::new("sh")
        .arg("-c")
        .arg("while kill -0 \"$1\" 2>/dev/null; do sleep 0.2; done; exec \"$0\"")
        .arg(&exe)
        .arg(std::process::id().to_string())
        .env_remove("CLIPS_UPDATE_FROM")
        .spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(newer("0.2.0", "0.1.0"));
        assert!(newer("v1.0.0", "0.9.9"));
        assert!(newer("0.10.0", "0.9.0"));
        assert!(!newer("0.1.0", "0.1.0"));
        assert!(!newer("0.1.0", "0.2.0"));
        assert!(!newer("garbage", "0.1.0"));
    }

    #[test]
    fn release_json() {
        let name = asset_name("0.3.0");
        let json = serde_json::json!({
            "tag_name": "v0.3.0",
            "assets": [{ "name": "other.zip", "browser_download_url": "https://x/other.zip" }, { "name": name, "browser_download_url": "https://x/file" }]
        });
        let r = parse_release(&json, "0.2.0").unwrap().unwrap();
        assert_eq!(r.version, "0.3.0");
        assert_eq!(r.asset, Some((name, "https://x/file".to_string())));
        assert!(parse_release(&json, "0.3.0").unwrap().is_none());
    }
}

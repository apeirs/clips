//! The few things that differ between Linux and Windows outside the recorder.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The user's Videos folder (localized on Windows, XDG on Linux).
pub fn videos_dir() -> PathBuf {
    gtk::glib::user_special_dir(gtk::glib::UserDirectory::Videos).unwrap_or_else(|| gtk::glib::home_dir().join("Videos"))
}

/// Clips' cache (thumbnails, filmstrips). On Windows GLib's cache dir is the browser cache, which Disk
/// Cleanup empties, so it lives with the app's data there.
pub fn cache_dir() -> PathBuf {
    if cfg!(windows) && std::env::var_os("XDG_CACHE_HOME").is_none() {
        gtk::glib::user_data_dir().join("clips").join("cache")
    } else {
        gtk::glib::user_cache_dir().join("clips")
    }
}

/// A bundled command-line tool (ffmpeg, ffprobe). On Windows it ships next to clips.exe and must
/// never flash a console window.
pub fn tool(name: &str) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let local = std::env::current_exe().ok().and_then(|e| Some(e.parent()?.join(format!("{name}.exe")))).filter(|p| p.exists());
        let mut c = Command::new(local.unwrap_or_else(|| PathBuf::from(name)));
        c.creation_flags(CREATE_NO_WINDOW);
        c
    }
    #[cfg(not(windows))]
    Command::new(name)
}

/// Like `tool`, at low CPU priority so a long encode never makes a game stutter.
pub fn tool_low(name: &str) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        let mut c = tool(name);
        c.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = Command::new("nice");
        c.args(["-n", "10", name]);
        c
    }
}

/// Where ffmpeg can write output that is thrown away.
pub const NULL_FILE: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

/// Identity of a file, so the same clip reached twice (hardlink, folder added twice) shows once.
pub fn file_id(path: &Path, md: &std::fs::Metadata) -> (u64, u64) {
    #[cfg(unix)]
    {
        let _ = path;
        use std::os::unix::fs::MetadataExt;
        (md.dev(), md.ino())
    }
    #[cfg(not(unix))]
    {
        let p = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        (crate::library::fnv(&p.to_string_lossy().to_lowercase()), md.len())
    }
}

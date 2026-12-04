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

/// GTK can't hand a file to other Windows apps by drag or clipboard (it never offers CF_HDROP), so on
/// Windows both go through the shell's own data object for the file, the one Explorer uses.
#[cfg(windows)]
fn shell_data_object(path: &Path) -> windows::core::Result<windows::Win32::System::Com::IDataObject> {
    use windows::Win32::System::Com::IBindCtx;
    use windows::Win32::UI::Shell::{BHID_DataObject, IShellItem, SHCreateItemFromParsingName};
    unsafe {
        let _ = windows::Win32::System::Ole::OleInitialize(None);
        let item: IShellItem = SHCreateItemFromParsingName(&windows::core::HSTRING::from(path), None::<&IBindCtx>)?;
        item.BindToHandler(None::<&IBindCtx>, &BHID_DataObject)
    }
}

/// Put a file on the clipboard, ready to paste into a chat or a folder.
pub fn copy_file(widget: &impl gtk::prelude::IsA<gtk::Widget>, path: &Path) {
    #[cfg(windows)]
    if copy_file_native(path) {
        return;
    }
    use gtk::prelude::*;
    let list = gtk::gdk::FileList::from_array(&[gtk::gio::File::for_path(path)]);
    widget.as_ref().clipboard().set_content(Some(&gtk::gdk::ContentProvider::for_value(&list.to_value()))).ok();
}

#[cfg(windows)]
fn copy_file_native(path: &Path) -> bool {
    use windows::Win32::System::Ole::{OleFlushClipboard, OleSetClipboard};
    // Flushed, so the file stays on the clipboard after Clips closes.
    // Another app (a clipboard manager) may hold the clipboard open for a moment.
    let r = shell_data_object(path).and_then(|obj| {
        let mut r = unsafe { OleSetClipboard(&obj) };
        for _ in 0..10 {
            if r.is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
            r = unsafe { OleSetClipboard(&obj) };
        }
        r.and_then(|_| unsafe { OleFlushClipboard() })
    });
    if let Err(e) = &r {
        eprintln!("copy: {e}");
    }
    r.is_ok()
}

/// Windows: drag `path` into another app with the shell's drag and drop, as Explorer does. Called when
/// GTK detects the drag; it starts once GTK's event is handled, if a mouse button is still down.
#[cfg(windows)]
pub fn drag_file(path: PathBuf, done: impl FnOnce() + 'static) {
    use std::cell::Cell;
    thread_local!(static DRAGGING: Cell<bool> = const { Cell::new(false) });
    if DRAGGING.with(|d| d.replace(true)) {
        return;
    }
    // High priority: a default idle waits behind every frame while a video plays, until the button is up.
    let mut job = Some((path, done));
    gtk::glib::idle_add_local_full(gtk::glib::Priority::HIGH, move || {
        let Some((path, done)) = job.take() else { return gtk::glib::ControlFlow::Break };
        use windows::Win32::System::Ole::{IDropSource, DROPEFFECT_COPY};
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
        let held = unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0 || GetAsyncKeyState(VK_RBUTTON.0 as i32) < 0 };
        if !held {
            eprintln!("drag: button already up");
        } else {
            // Copy only: a drop must never move the clip out of the library.
            let r = shell_data_object(&path).and_then(|obj| unsafe { windows::Win32::UI::Shell::SHDoDragDrop(None, &obj, None::<&IDropSource>, DROPEFFECT_COPY) });
            eprintln!("drag: {} -> {r:?}", path.display());
        }
        done();
        DRAGGING.with(|d| d.set(false));
        gtk::glib::ControlFlow::Break
    });
}

#[cfg(all(test, windows))]
mod tests {
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::System::Ole::CF_HDROP;
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

    #[test]
    #[ignore = "replaces the clipboard; CI runs it"]
    fn copied_file_pastes_into_other_apps() {
        let f = std::env::temp_dir().join("Clips clipboard test ø.mp4");
        std::fs::write(&f, b"x").unwrap();
        assert!(super::copy_file_native(&f));
        let mut buf = [0u16; 1024];
        let n = unsafe {
            OpenClipboard(None).unwrap();
            let h = GetClipboardData(CF_HDROP.0 as u32);
            let n = h.map(|h| DragQueryFileW(HDROP(h.0), 0, Some(&mut buf))).unwrap_or(0);
            CloseClipboard().unwrap();
            n
        };
        // Same file, whichever form (TEMP may be a short 8.3 path).
        let pasted = std::fs::canonicalize(String::from_utf16_lossy(&buf[..n as usize]));
        assert_eq!(pasted.ok(), std::fs::canonicalize(&f).ok());
        std::fs::remove_file(&f).ok();
    }
}

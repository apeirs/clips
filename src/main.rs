#![cfg_attr(windows, windows_subsystem = "windows")]

mod clip;
mod editor;
mod export;
mod library;
mod media;
mod platform;
mod recorder;
mod thumb;
mod update;
mod window;

use adw::prelude::*;
use gtk::{gdk, glib};

pub const APP_ID: &str = "org.local.Clips";

const CSS: &str = r#"
.page-header { padding: 22px 30px 6px 30px; }
.page-title { font-size: 30px; font-weight: 800; letter-spacing: -0.4px; }
.page-stats { font-size: 13px; opacity: 0.55; font-feature-settings: "tnum"; }

gridview.clip-grid { background: transparent; padding: 4px 20px 28px 20px; }
gridview.clip-grid > child {
    padding: 10px; border-radius: 18px; background: transparent;
    transition: background 200ms ease;
}
gridview.clip-grid > child:hover { background: alpha(currentColor, 0.045); }
gridview.clip-grid > child:focus-visible { outline: 2px solid var(--accent-color); outline-offset: -2px; }

.thumb {
    border-radius: 12px;
    background: alpha(currentColor, 0.07);
    box-shadow: 0 1px 2px alpha(black, 0.25), 0 6px 16px alpha(black, 0.16);
    transition: box-shadow 220ms ease, transform 220ms ease;
}
gridview.clip-grid > child:hover .thumb {
    transform: translateY(-2px);
    box-shadow: 0 2px 4px alpha(black, 0.3), 0 14px 30px alpha(black, 0.34);
}
.badge {
    background: alpha(black, 0.62); color: white; border-radius: 7px;
    padding: 2px 7px; font-size: 11px; font-weight: 700; font-feature-settings: "tnum";
}
.fav-star { color: #ffcc00; -gtk-icon-shadow: 0 1px 3px alpha(black, 0.6); }
.card-title { font-weight: 600; font-size: 14px; margin-top: 10px; }
.card-sub { font-size: 12.5px; opacity: 0.58; margin-top: 1px; }

.clip-menu button { padding: 6px 12px; min-height: 22px; border-radius: 8px; font-weight: normal; }
.clip-menu button.delete { color: #ff4d4d; }
.clip-menu button.delete:hover, .clip-menu button.delete:focus-visible { background: alpha(#ff4d4d, 0.18); }

.navigation-sidebar row { min-height: 34px; border-radius: 8px; }
.sidebar-heading { font-size: 12px; font-weight: 700; opacity: 0.5; margin: 16px 8px 4px 8px; }
.count { font-size: 12px; opacity: 0.45; font-feature-settings: "tnum"; }
.indexing { font-size: 12px; opacity: 0.6; font-feature-settings: "tnum"; }

.player-video { background: black; }
.player-video:focus-visible { outline: none; }
.player-info { padding: 16px 26px 20px 26px; }
.player-title { font-size: 21px; font-weight: 800; }
.drag-grip {
    padding: 8px 14px; border-radius: 999px; font-weight: 600; font-size: 13px;
    background: alpha(currentColor, 0.07); transition: background 150ms ease;
}
.drag-grip:hover { background: alpha(currentColor, 0.13); }

.editor-preview { background: black; }
.transport { padding: 6px 18px 4px 18px; }
.panel-handle { min-height: 12px; border-top: 1px solid alpha(currentColor, 0.08); }
.panel-grip {
    min-width: 40px; min-height: 4px; border-radius: 999px;
    background: alpha(currentColor, 0.18); transition: background 150ms ease;
}
.panel-handle:hover .panel-grip { background: alpha(currentColor, 0.4); }
.play-button { min-width: 40px; min-height: 40px; }
.editor-time { font-weight: 600; font-size: 14px; margin-left: 6px; }
.timeline { margin: 2px 4px 6px 4px; }
.mixer { padding: 6px 18px 18px 18px; }
.mixer-row { padding: 4px 12px; min-height: 44px; }
.file-chip {
    padding: 14px 18px; border-radius: 16px; background: alpha(currentColor, 0.07);
    transition: background 150ms ease;
}
.file-chip:hover { background: alpha(currentColor, 0.12); }
.export-footer { padding: 12px 24px 18px 24px; border-top: 1px solid alpha(currentColor, 0.1); }
.pill-small { padding: 2px 8px; min-height: 26px; border-radius: 999px; font-feature-settings: "tnum"; }
.replay-status { margin: 6px; padding: 8px 10px; border-radius: 10px; }
.replay-on { color: #ff453a; }
.player-meta { font-size: 13px; opacity: 0.6; font-feature-settings: "tnum"; }
"#;

fn main() -> glib::ExitCode {
    // Windows: a GUI program has no console; print to the one it was started from, if any.
    #[cfg(windows)]
    if std::env::args().len() > 1 {
        unsafe {
            let _ = windows::Win32::System::Console::AttachConsole(windows::Win32::System::Console::ATTACH_PARENT_PROCESS);
        }
    }
    // Shortcut commands (GNOME shortcuts, scripts): no window, just talk to the recorder and exit.
    match std::env::args().nth(1).as_deref() {
        Some("--save") => return glib::ExitCode::from(recorder::save_clip(&library::Store::load().recorder) as u8),
        Some("--record") => return glib::ExitCode::from(recorder::toggle_record(&library::Store::load().recorder) as u8),
        #[cfg(windows)]
        Some("--recorder") => return glib::ExitCode::from(recorder::run_recorder() as u8),
        Some("--version") => {
            println!("Clips {}", env!("CARGO_PKG_VERSION"));
            return glib::ExitCode::SUCCESS;
        }
        Some("--update") => {
            return match update::check().and_then(|r| r.map(|r| update::prepare(&r)).transpose()) {
                Ok(None) => {
                    println!("Clips {} is the latest version", update::current());
                    glib::ExitCode::SUCCESS
                }
                Ok(Some(update::Prepared::Installed(v))) => {
                    println!("Clips {v} is installed and runs from the next start");
                    glib::ExitCode::SUCCESS
                }
                Ok(Some(update::Prepared::Ready(v))) => {
                    println!("Clips {v} is downloaded and installs when Clips opens or closes");
                    glib::ExitCode::SUCCESS
                }
                Ok(Some(update::Prepared::Manual(v))) => {
                    println!("Clips {v} is out: {}", update::RELEASES);
                    glib::ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("Couldn't update: {e}");
                    glib::ExitCode::FAILURE
                }
            };
        }
        Some("--game") => {
            println!("{}", recorder::running_game().unwrap_or_else(|| "(none)".into()));
            return glib::ExitCode::SUCCESS;
        }
        _ => {}
    }
    // An update downloaded last time installs now and opens Clips again.
    #[cfg(windows)]
    if update::install_pending(&library::Store::load()) {
        return glib::ExitCode::SUCCESS;
    }
    // The editor's preview runs its own GStreamer pipeline.
    if let Err(e) = gstreamer::init() {
        eprintln!("GStreamer: {e}");
    }
    let app = adw::Application::builder().application_id(APP_ID).build();
    // Headless test runs must not hand over to (or block) a window that is already open.
    if std::env::var_os("CLIPS_SHOT").is_some() {
        app.set_flags(gtk::gio::ApplicationFlags::NON_UNIQUE);
    }
    app.connect_startup(|_| {
        adw::StyleManager::default().set_color_scheme(adw::ColorScheme::PreferDark);
        let css = gtk::CssProvider::new();
        css.load_from_string(CSS);
        gtk::style_context_add_provider_for_display(
            &gdk::Display::default().expect("display"),
            &css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    });
    app.connect_activate(|app| match app.active_window() {
        Some(w) => w.present(),
        None => window::build(app),
    });
    app.run_with_args::<&str>(&[])
}

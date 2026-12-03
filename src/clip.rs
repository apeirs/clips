//! `ClipObject`: one clip as a GObject, so list cards can bind to its properties.

use crate::library::{self, Meta};
use gtk::{gio, glib, prelude::*, subclass::prelude::*};
use std::path::{Path, PathBuf};

mod imp {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[derive(glib::Properties, Default)]
    #[properties(wrapper_type = super::ClipObject)]
    pub struct ClipObject {
        #[property(get, set)]
        path: RefCell<String>,
        #[property(get, set)]
        title: RefCell<String>,
        #[property(get, set)]
        subtitle: RefCell<String>,
        /// Empty when the game is unknown.
        #[property(get, set)]
        game: RefCell<String>,
        #[property(get, set)]
        date: Cell<i64>,
        #[property(get, set)]
        duration: Cell<f64>,
        #[property(get, set)]
        duration_text: RefCell<String>,
        #[property(get, set)]
        size: Cell<u64>,
        #[property(get, set)]
        width: Cell<u32>,
        #[property(get, set)]
        height: Cell<u32>,
        #[property(get, set, nullable)]
        thumb_file: RefCell<Option<gio::File>>,
        #[property(get, set)]
        favorite: Cell<bool>,
        #[property(get, set)]
        hidden: Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ClipObject {
        const NAME: &'static str = "ClipsClipObject";
        type Type = super::ClipObject;
    }

    #[glib::derived_properties]
    impl ObjectImpl for ClipObject {}
}

glib::wrapper! {
    pub struct ClipObject(ObjectSubclass<imp::ClipObject>);
}

pub fn format_duration(secs: f64) -> String {
    let s = secs.round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

pub fn format_date(ts: i64) -> String {
    use chrono::{Local, TimeZone};
    Local.timestamp_opt(ts, 0).single().map_or_else(String::new, |d| d.format("%-d %b %Y, %H:%M").to_string())
}

pub fn format_day(ts: i64) -> String {
    use chrono::{Local, TimeZone};
    Local.timestamp_opt(ts, 0).single().map_or_else(String::new, |d| d.format("%-d %b %Y").to_string())
}

pub fn format_size(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1e9 {
        format!("{:.1} GB", b / 1e9)
    } else {
        format!("{:.0} MB", (b / 1e6).max(1.0))
    }
}

impl ClipObject {
    pub fn new(path: &str) -> Self {
        glib::Object::builder().property("path", path).build()
    }

    /// Refresh every derived field from the stored metadata.
    pub fn update(&self, meta: &Meta, roots: &[PathBuf]) {
        let path = self.path();
        let p = Path::new(&path);
        let full = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let stem = strip_trim_suffix(&full).to_string();
        let trimmed = stem.len() != full.len();
        let game = meta.game.clone().or_else(|| library::detect_game(p, roots));
        let date = library::date_from_name(&stem).unwrap_or(meta.mtime);
        let generic = library::name_is_generic(&stem, game.as_deref());
        let (title, subtitle) = match (&game, generic) {
            (Some(g), true) => (format_date(date), g.clone()),
            (None, true) => (format_date(date), folder_label(p)),
            (Some(g), false) => (stem.clone(), format!("{g} · {}", format_day(date))),
            (None, false) => (stem.clone(), format_day(date)),
        };
        let title = if trimmed { format!("{title} (Trimmed)") } else { title };
        self.set_title(title);
        self.set_subtitle(subtitle);
        self.set_game(game.unwrap_or_default());
        self.set_date(date);
        self.set_duration(meta.duration);
        self.set_duration_text(format_duration(meta.duration));
        self.set_size(meta.size);
        self.set_width(meta.width);
        self.set_height(meta.height);
        self.set_favorite(meta.favorite);
        self.set_hidden(meta.hidden);
        let thumb = library::thumb_path(&path, meta);
        self.set_thumb_file(thumb.exists().then(|| gio::File::for_path(thumb)));
    }
}

/// Where a clip without a game came from: "Desktop Capture", "Instant Replay" or its folder.
fn folder_label(p: &Path) -> String {
    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    if stem.starts_with("DESKTOPCAPTURE") || stem.starts_with("Desktop ") {
        return "Desktop Capture".into();
    }
    if stem.starts_with("Recording_") {
        return "Recording".into();
    }
    if stem.starts_with("Replay_") || stem.starts_with("Clip_") {
        return "Instant Replay".into();
    }
    p.parent().and_then(|d| d.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// "Name (trim)" / "Name (trim 2)" -> "Name": trims made in the player keep the original's name.
pub fn strip_trim_suffix(stem: &str) -> &str {
    match stem.rfind(" (trim") {
        Some(i) if stem.ends_with(')') => &stem[..i],
        _ => stem,
    }
}

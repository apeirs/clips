//! Clip editor: cut a clip into pieces, join other clips onto it, mix its audio tracks, then export.
//! The preview is a GStreamer pipeline with one volume element per audio track, so muting a track
//! or turning it down is heard right away.

use crate::export::{self, Job, Segment, Source, Track};
use crate::library::Edit;
use adw::prelude::*;
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as gst_app;
use gtk::{cairo, gdk, gio, glib, pango};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PAD: f64 = 14.0;
const GAP: f64 = 4.0;
const HANDLE: f64 = 12.0;
const YELLOW: (f64, f64, f64) = (1.0, 0.839, 0.039);
const STRIP_TILE: (u32, u32) = (128, 72);
const STRIP_TILES: u32 = 40;

struct Frame {
    w: i32,
    h: i32,
    data: glib::Bytes,
}

struct Playback {
    src: usize,
    pipeline: gst::Pipeline,
    _watch: gst::bus::BusWatchGuard,
    ready: bool,
}

/// Where a piece sits on the timeline: the piece covers `x0..x1`; its film strip spans `px0..px1` and shows
/// source times `t0..t1`, dimmed outside the piece (footage that is cut off but can be dragged back in).
#[derive(Clone, Copy)]
struct Span {
    x0: f64,
    x1: f64,
    px0: f64,
    px1: f64,
    t0: f64,
    t1: f64,
}

#[derive(Clone)]
enum Drag {
    Scrub,
    /// Trimming piece `seg` from the layout `base` at the press. The scale (`pps`, pixels per second) stays
    /// fixed and everything on the dragged side moves with the handle, so the handle follows the pointer.
    /// The dragged edge may go from source time `lo` to `hi`.
    Trim { seg: usize, left: bool, orig: Segment, pps: f64, base: Vec<Span>, lo: f64, hi: f64 },
}

pub struct Editor {
    pub page: adw::NavigationPage,
    title: adw::WindowTitle,
    /// The video; full screen moves it out of `preview` and back.
    pub picture: gtk::Picture,
    pub preview: gtk::Box,
    timeline: gtk::DrawingArea,
    time_label: gtk::Label,
    play_btn: gtk::Button,
    mixer: gtk::ListBox,
    mixer_empty: gtk::Label,
    mixer_hint: gtk::Label,
    toasts: adw::ToastOverlay,
    sources: RefCell<Vec<Source>>,
    strips: RefCell<Vec<Option<cairo::ImageSurface>>>,
    segs: RefCell<Vec<Segment>>,
    tracks: RefCell<Vec<Track>>,
    selected: Cell<Option<usize>>,
    undo: RefCell<Vec<Vec<Segment>>>,
    redo: RefCell<Vec<Vec<Segment>>>,
    playback: RefCell<Option<Playback>>,
    /// (volume, muted) per track, shared with the streaming thread that builds the audio branches.
    mix: Arc<Mutex<Vec<(f64, bool)>>>,
    cur: Cell<usize>,
    pos: Cell<f64>,
    playing: Cell<bool>,
    pending: Cell<Option<(f64, bool)>>,
    frames: async_channel::Sender<Frame>,
    drag: RefCell<Option<Drag>>,
    /// Seconds the timeline width stands for, kept after a trim so trimming never zooms the timeline;
    /// 0 = fit (reset by splits, deletes, joins, undo).
    span: Cell<f64>,
    /// The game of the clip being edited ("" if unknown), to name its game sound track.
    game: RefCell<String>,
    name: RefCell<String>,
    settings: Rc<RefCell<export::Settings>>,
    save_settings: Rc<dyn Fn()>,
    on_export: Rc<dyn Fn(PathBuf)>,
    /// Saves the edit of a clip (None: back to the original).
    on_edit: Rc<dyn Fn(&Path, Option<Edit>)>,
    /// When the edit last changed, until it is saved.
    unsaved: Cell<Option<Instant>>,
    revert_btn: gtk::Button,
}

/// The edit to remember for the clip `sources[0]`, or None if nothing differs from the original.
fn to_edit(sources: &[Source], segs: &[Segment], tracks: &[Track]) -> Option<Edit> {
    let first = sources.first()?;
    // Joined clips that were cut out again are left behind.
    let used: Vec<usize> = (0..sources.len()).filter(|&i| i == 0 || segs.iter().any(|s| s.src == i)).collect();
    let edit = Edit {
        joined: used[1..].iter().map(|&i| sources[i].path.clone()).collect(),
        pieces: segs.iter().filter_map(|s| Some((used.iter().position(|&u| u == s.src)?, s.start, s.end))).collect(),
        sound: tracks.iter().map(|t| (t.volume, t.muted)).collect(),
    };
    let original = edit.pieces == [(0, 0.0, first.duration)] && edit.sound.iter().all(|s| *s == (1.0, false));
    (!original).then_some(edit)
}

/// The pieces of a saved edit. `at` says which source each of its files is now (None: the file is gone).
fn to_segments(edit: &Edit, at: &[Option<usize>], sources: &[Source]) -> Vec<Segment> {
    edit.pieces
        .iter()
        .filter_map(|&(file, start, end)| {
            let src = at.get(file).copied().flatten()?;
            let dur = sources.get(src)?.duration;
            let seg = Segment { src, start: start.clamp(0.0, dur), end: end.clamp(0.0, dur) };
            (seg.len() > 0.05).then_some(seg)
        })
        .collect()
}

fn fmt_time(t: f64) -> String {
    let t = t.max(0.0);
    format!("{}.{}", crate::clip::format_duration(t.floor()), ((t.fract() * 10.0) as u32).min(9))
}

fn rounded(cr: &cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -90f64.to_radians(), 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, 90f64.to_radians());
    cr.arc(x + r, y + h - r, r, 90f64.to_radians(), 180f64.to_radians());
    cr.arc(x + r, y + r, r, 180f64.to_radians(), 270f64.to_radians());
    cr.close_path();
}

/// A strip of small frames across the whole clip, cached in ~/.cache/clips/strips.
fn strip_path(src: &Path) -> PathBuf {
    let meta = std::fs::metadata(src).ok();
    let key = format!("{}\0{}\0{:?}\0{STRIP_TILES}", src.display(), meta.as_ref().map_or(0, |m| m.len()), meta.and_then(|m| m.modified().ok()));
    crate::platform::cache_dir().join("strips").join(format!("{:016x}.png", crate::library::fnv(&key)))
}

fn make_strip(src: &Path, duration: f64) -> Option<PathBuf> {
    let out = strip_path(src);
    if out.exists() {
        return Some(out);
    }
    std::fs::create_dir_all(out.parent()?).ok()?;
    const N: u32 = STRIP_TILES;
    let tmp = out.with_extension("tmp.png");
    let ok = crate::platform::tool_low("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y"])
        // Long clips: decode keyframes only (fast). Short ones have too few keyframes to fill the strip.
        .args(if duration > 60.0 { &["-skip_frame", "nokey"][..] } else { &[][..] })
        .arg("-i")
        .arg(src)
        .args(["-vf", &format!("fps={:.6},scale={w}:{h}:force_original_aspect_ratio=increase,crop={w}:{h},tile={N}x1", (N as f64 + 2.0) / duration.max(0.5), w = STRIP_TILE.0, h = STRIP_TILE.1), "-frames:v", "1", "-an"])
        .arg(&tmp)
        .status()
        .is_ok_and(|s| s.success());
    (ok && std::fs::rename(&tmp, &out).is_ok()).then_some(out)
}

impl Editor {
    pub fn new(settings: Rc<RefCell<export::Settings>>, save_settings: Rc<dyn Fn()>, on_export: Rc<dyn Fn(PathBuf)>, on_edit: Rc<dyn Fn(&Path, Option<Edit>)>) -> Rc<Editor> {
        let picture = gtk::Picture::builder().content_fit(gtk::ContentFit::Contain).vexpand(true).hexpand(true).build();
        let preview = gtk::Box::new(gtk::Orientation::Vertical, 0);
        preview.add_css_class("editor-preview");
        preview.append(&picture);

        let btn = |icon: &str, tip: &str, action: &str| gtk::Button::builder().icon_name(icon).tooltip_text(tip).action_name(action).css_classes(["flat", "circular"]).build();
        let play_btn = gtk::Button::builder().icon_name("media-playback-start-symbolic").tooltip_text("Play (Space)").action_name("ed.play").css_classes(["circular", "play-button"]).build();
        let time_label = gtk::Label::builder().css_classes(["numeric", "editor-time"]).build();
        let transport = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        transport.add_css_class("transport");
        transport.append(&play_btn);
        transport.append(&time_label);
        let spacer = gtk::Box::builder().hexpand(true).build();
        transport.append(&spacer);
        transport.append(&btn("edit-cut-symbolic", "Split at Playhead (S)", "ed.split"));
        transport.append(&btn("user-trash-symbolic", "Delete Piece (Delete)", "ed.delete"));
        transport.append(&btn("go-previous-symbolic", "Move Piece Left (Alt+←)", "ed.move-left"));
        transport.append(&btn("go-next-symbolic", "Move Piece Right (Alt+→)", "ed.move-right"));
        transport.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        let add = gtk::Button::builder().action_name("ed.add").tooltip_text("Join Another Clip to the End (you can also drop clips here)").css_classes(["flat"]).build();
        add.set_child(Some(&adw::ButtonContent::builder().icon_name("list-add-symbolic").label("Add Clip").build()));
        transport.append(&add);

        let timeline = gtk::DrawingArea::builder().content_height(76).hexpand(true).css_classes(["timeline"]).build();
        timeline.set_focusable(true);

        let mixer = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
        let mixer_empty = gtk::Label::builder().label("This clip has no sound.").css_classes(["dim-label"]).xalign(0.0).build();
        let mixer_hint = gtk::Label::builder()
            .label("This clip has all its sound on one track, so game, voice chat and microphone can't be set apart. Clips you record from now on keep them on separate tracks.")
            .wrap(true)
            .xalign(0.0)
            .css_classes(["dim-label", "caption"])
            .visible(false)
            .build();
        let mixer_head = gtk::Label::builder().label("Audio").xalign(0.0).css_classes(["heading"]).build();
        let mixer_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
        mixer_box.add_css_class("mixer");
        mixer_box.append(&mixer_head);
        mixer_box.append(&mixer);
        mixer_box.append(&mixer_empty);
        mixer_box.append(&mixer_hint);

        // The audio part scrolls; drag the handle to give the video or the audio more room
        // (double-click it to fit). The play row and timeline always stay.
        let panel = gtk::ScrolledWindow::builder().child(&mixer_box).hscrollbar_policy(gtk::PolicyType::Never).propagate_natural_height(true).build();
        let handle = gtk::Box::builder().css_classes(["panel-handle"]).tooltip_text("Drag to resize, double-click to fit").build();
        handle.append(&gtk::Box::builder().css_classes(["panel-grip"]).halign(gtk::Align::Center).valign(gtk::Align::Center).hexpand(true).build());
        handle.set_cursor_from_name(Some("row-resize"));

        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        body.append(&preview);
        body.append(&handle);
        body.append(&transport);
        body.append(&timeline);
        body.append(&panel);
        // None fits the audio part; Some(h) fixes its height. Returns the height used.
        let set_height = {
            let (panel, preview, mixer_box) = (panel.clone(), preview.clone(), mixer_box.clone());
            move |h: Option<i32>| {
                panel.set_max_content_height(-1);
                let Some(h) = h else {
                    panel.set_visible(true);
                    panel.set_min_content_height(-1);
                    panel.set_propagate_natural_height(true);
                    return None;
                };
                let full = mixer_box.measure(gtk::Orientation::Vertical, Some(panel.width()).filter(|&w| w > 0).unwrap_or(-1)).1;
                // Keep some video in view.
                let shown = if panel.is_visible() { panel.height() } else { 0 };
                let room = if preview.height() > 0 { shown + preview.height() - 140 } else { full };
                let h = h.min(full).min(room).max(0);
                // A scroller can't get thinner than its scrollbar: below that, close the audio part.
                let h = if h < 40 { 0 } else { h };
                panel.set_visible(h > 0);
                panel.set_propagate_natural_height(false);
                panel.set_min_content_height(h);
                panel.set_max_content_height(h);
                Some(h)
            }
        };
        let saved = settings.borrow().panel_height;
        if saved.is_some() {
            set_height(saved);
        }
        let drag = gtk::GestureDrag::new();
        let start = Rc::new(Cell::new(0));
        let (p, st) = (panel.clone(), start.clone());
        drag.connect_drag_begin(move |_, _, _| st.set(if p.is_visible() { p.height() } else { 0 }));
        let (sets, set) = (settings.clone(), set_height.clone());
        drag.connect_drag_update(move |_, _, dy| {
            sets.borrow_mut().panel_height = set(Some(start.get() - dy as i32));
        });
        let save = save_settings.clone();
        drag.connect_drag_end(move |_, _, _| save());
        handle.add_controller(drag);
        let reset = gtk::GestureClick::new();
        let (sets, save) = (settings.clone(), save_settings.clone());
        reset.connect_pressed(move |_, n, _, _| {
            if n == 2 {
                sets.borrow_mut().panel_height = set_height(None);
                save();
            }
        });
        handle.add_controller(reset);

        let title = adw::WindowTitle::new("Edit", "");
        let header = adw::HeaderBar::new();
        header.set_title_widget(Some(&title));
        header.pack_start(&gtk::Button::builder().icon_name("edit-undo-symbolic").tooltip_text("Undo (Ctrl+Z)").action_name("ed.undo").build());
        header.pack_start(&gtk::Button::builder().icon_name("edit-redo-symbolic").tooltip_text("Redo (Ctrl+Shift+Z)").action_name("ed.redo").build());
        let revert_btn = gtk::Button::builder().icon_name("document-revert-symbolic").tooltip_text("Revert to Original").action_name("ed.revert").visible(false).build();
        header.pack_start(&revert_btn);
        let export_btn = gtk::Button::builder().label("Export…").tooltip_text("Export (Ctrl+E)").action_name("ed.export").css_classes(["suggested-action"]).build();
        header.pack_end(&export_btn);
        header.pack_end(&gtk::Button::builder().icon_name("view-fullscreen-symbolic").tooltip_text("Full Screen (F)").action_name("win.fullscreen").build());
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&body));
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.set_content(Some(&toasts));
        let page = adw::NavigationPage::builder().child(&view).title("Edit").tag("editor").build();

        let (tx, rx) = async_channel::bounded::<Frame>(2);
        let ed = Rc::new(Editor {
            page,
            title,
            picture: picture.clone(),
            preview: preview.clone(),
            timeline: timeline.clone(),
            time_label,
            play_btn,
            mixer,
            mixer_empty,
            mixer_hint,
            toasts,
            sources: RefCell::new(vec![]),
            strips: RefCell::new(vec![]),
            segs: RefCell::new(vec![]),
            tracks: RefCell::new(vec![]),
            selected: Cell::new(None),
            undo: RefCell::new(vec![]),
            redo: RefCell::new(vec![]),
            playback: RefCell::new(None),
            mix: Arc::new(Mutex::new(vec![])),
            cur: Cell::new(0),
            pos: Cell::new(0.0),
            playing: Cell::new(false),
            pending: Cell::new(None),
            frames: tx,
            drag: RefCell::new(None),
            span: Cell::new(0.0),
            game: RefCell::new(String::new()),
            name: RefCell::new(String::new()),
            settings,
            save_settings,
            on_export,
            on_edit,
            unsaved: Cell::new(None),
            revert_btn,
        });

        glib::spawn_future_local(async move {
            while let Ok(f) = rx.recv().await {
                let tex = gdk::MemoryTexture::new(f.w, f.h, gdk::MemoryFormat::R8g8b8a8, &f.data, f.w as usize * 4);
                picture.set_paintable(Some(&tex));
            }
        });

        let w = Rc::downgrade(&ed);
        timeline.set_draw_func(move |_, cr, width, height| {
            if let Some(ed) = w.upgrade() {
                ed.draw(cr, width as f64, height as f64);
            }
        });
        ed.install_input();
        ed.install_actions();

        let w = Rc::downgrade(&ed);
        glib::timeout_add_local(Duration::from_millis(33), move || match w.upgrade() {
            Some(ed) => {
                ed.tick();
                glib::ControlFlow::Continue
            }
            None => glib::ControlFlow::Break,
        });
        let w = Rc::downgrade(&ed);
        ed.page.connect_hidden(move |_| {
            if let Some(ed) = w.upgrade() {
                ed.stop();
                ed.save_edit();
            }
        });
        ed
    }

    // ---- loading

    /// Start editing `path`, from its saved `edit` if it has one; `name` seeds the export file name.
    pub fn open(self: &Rc<Self>, path: &Path, name: &str, game: &str, edit: Option<&Edit>) {
        self.stop();
        self.save_edit();
        *self.game.borrow_mut() = game.to_string();
        self.sources.borrow_mut().clear();
        self.strips.borrow_mut().clear();
        self.segs.borrow_mut().clear();
        self.tracks.borrow_mut().clear();
        self.undo.borrow_mut().clear();
        self.redo.borrow_mut().clear();
        self.selected.set(None);
        self.span.set(0.0);
        self.cur.set(0);
        self.pos.set(0.0);
        self.picture.set_paintable(None::<&gdk::Paintable>);
        *self.name.borrow_mut() = name.to_string();
        self.title.set_subtitle(name);
        self.append(&[path.to_path_buf()]);
        if let Some(e) = edit {
            self.restore(e);
        }
        // Loading is not a change.
        self.unsaved.set(None);
        self.seek(0.0, gst::SeekFlags::ACCURATE);
    }

    /// Put a saved edit back on the clip that is open.
    fn restore(self: &Rc<Self>, edit: &Edit) {
        if self.sources.borrow().is_empty() {
            return;
        }
        let find = |p: &Path| self.sources.borrow().iter().position(|s| s.path == p);
        let mut at = vec![Some(0)];
        for p in &edit.joined {
            if find(p).is_none() {
                self.append(std::slice::from_ref(p));
            }
            at.push(find(p));
        }
        let segs = to_segments(edit, &at, &self.sources.borrow());
        if !segs.is_empty() {
            *self.segs.borrow_mut() = segs;
        }
        self.set_sound(&edit.sound);
        self.changed();
    }

    fn set_sound(self: &Rc<Self>, sound: &[(f64, bool)]) {
        for (t, &(volume, muted)) in self.tracks.borrow_mut().iter_mut().zip(sound) {
            t.volume = volume.clamp(0.0, 2.0);
            t.muted = muted;
        }
        for i in 0..self.tracks.borrow().len() {
            self.apply_mix(i);
        }
        self.rebuild_mixer();
    }

    fn edit(&self) -> Option<Edit> {
        to_edit(&self.sources.borrow(), &self.segs.borrow(), &self.tracks.borrow())
    }

    /// The edit changed: it is saved once it has settled (`tick`), or when the editor closes.
    fn touch(&self) {
        self.unsaved.set(Some(Instant::now()));
        self.revert_btn.set_visible(self.edit().is_some());
    }

    pub fn save_edit(&self) {
        if self.unsaved.take().is_none() {
            return;
        }
        let path = self.sources.borrow().first().map(|s| s.path.clone());
        if let Some(p) = path {
            (self.on_edit)(&p, self.edit());
        }
    }

    /// Drop every cut, joined clip and volume change.
    fn revert(self: &Rc<Self>) {
        let (Some(before), Some(first)) = (self.edit(), self.sources.borrow().first().cloned()) else { return };
        self.snapshot();
        *self.segs.borrow_mut() = vec![Segment { src: 0, start: 0.0, end: first.duration }];
        let tracks = self.tracks.borrow().len();
        self.set_sound(&vec![(1.0, false); tracks]);
        self.selected.set(None);
        self.changed();
        self.seek(0.0, gst::SeekFlags::ACCURATE);
        let toast = adw::Toast::builder().title("Back to the original clip").button_label("Undo").timeout(6).build();
        let w = Rc::downgrade(self);
        toast.connect_button_clicked(move |_| {
            let Some(ed) = w.upgrade() else { return };
            // Not if another clip was opened meanwhile.
            if ed.sources.borrow().first().is_some_and(|s| s.path == first.path) {
                ed.restore(&before);
                ed.seek(0.0, gst::SeekFlags::ACCURATE);
            }
        });
        self.toasts.add_toast(toast);
    }

    fn append(self: &Rc<Self>, paths: &[PathBuf]) -> usize {
        let mut added = 0;
        for p in paths {
            let Some(src) = export::probe(p) else {
                self.toast(&format!("Can't read {}", p.file_name().unwrap_or_default().to_string_lossy()));
                continue;
            };
            if src.width == 0 {
                self.toast("Only video files can be added");
                continue;
            }
            let known = self.sources.borrow().iter().position(|s| s.path == src.path);
            let idx = match known {
                Some(i) => i,
                None => {
                    self.sources.borrow_mut().push(src.clone());
                    self.strips.borrow_mut().push(None);
                    let i = self.sources.borrow().len() - 1;
                    self.load_strip(i);
                    i
                }
            };
            self.segs.borrow_mut().push(Segment { src: idx, start: 0.0, end: src.duration });
            added += 1;
        }
        self.sync_tracks();
        self.changed();
        added
    }

    fn load_strip(self: &Rc<Self>, i: usize) {
        let (path, dur) = {
            let s = &self.sources.borrow()[i];
            (s.path.clone(), s.duration)
        };
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let _ = tx.send_blocking(make_strip(&path, dur));
        });
        let w = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Ok(Some(png)) = rx.recv().await else { return };
            let Some(ed) = w.upgrade() else { return };
            if let Ok(mut f) = std::fs::File::open(&png) {
                if let Ok(surface) = cairo::ImageSurface::create_from_png(&mut f) {
                    if let Some(slot) = ed.strips.borrow_mut().get_mut(i) {
                        *slot = Some(surface);
                    }
                    ed.timeline.queue_draw();
                }
            }
        });
    }

    /// One mixer track per audio stream index, named from the recorder's notes on the file.
    fn sync_tracks(self: &Rc<Self>) {
        let sources = self.sources.borrow();
        let n = sources.iter().map(|s| s.audio).max().unwrap_or(0);
        let mut tracks = self.tracks.borrow_mut();
        let old = tracks.len();
        for i in old..n {
            // The recorder's notes on the file first, then the stream's own tags.
            let name = sources
                .iter()
                .filter(|s| s.audio > i)
                .find_map(|s| crate::recorder::track_names(&s.path).get(i).cloned().filter(|n| !n.is_empty()))
                .or_else(|| sources.iter().find_map(|s| s.audio_tags.get(i).and_then(|t| crate::recorder::track_label(t, &self.game.borrow()))))
                .unwrap_or_else(|| if n == 1 { self.game_or_desktop() } else { format!("Track {}", i + 1) });
            tracks.push(Track { name, volume: 1.0, muted: false });
        }
        *self.mix.lock().unwrap() = tracks.iter().map(|t| (t.volume, t.muted)).collect();
        // One combined track (older clips): say why there is nothing to set apart.
        let combined = n == 1 && tracks[0].name != "Microphone" && sources.iter().all(|s| s.audio <= 1 && crate::recorder::track_names(&s.path).is_empty());
        self.mixer_hint.set_visible(combined);
        drop(tracks);
        drop(sources);
        if old != n || n == 0 {
            self.rebuild_mixer();
        }
    }

    fn game_or_desktop(&self) -> String {
        let g = self.game.borrow();
        if g.is_empty() { "Desktop".into() } else { g.clone() }
    }

    fn rebuild_mixer(self: &Rc<Self>) {
        while let Some(c) = self.mixer.first_child() {
            self.mixer.remove(&c);
        }
        let tracks = self.tracks.borrow().clone();
        self.mixer.set_visible(!tracks.is_empty());
        self.mixer_empty.set_visible(tracks.is_empty());
        for (i, t) in tracks.iter().enumerate() {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            row.add_css_class("mixer-row");
            let mute = gtk::ToggleButton::builder().active(t.muted).valign(gtk::Align::Center).css_classes(["flat", "circular"]).build();
            let icon = |m: bool| if m { "audio-volume-muted-symbolic" } else { "audio-volume-high-symbolic" };
            mute.set_icon_name(icon(t.muted));
            mute.set_tooltip_text(Some(if t.muted { "Unmute" } else { "Mute" }));
            let label = gtk::Label::builder().label(&t.name).tooltip_text(&t.name).xalign(0.0).width_chars(20).max_width_chars(20).ellipsize(pango::EllipsizeMode::End).build();
            let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 200.0, 1.0);
            scale.set_value(t.volume * 100.0);
            scale.set_hexpand(true);
            scale.set_draw_value(false);
            scale.add_mark(100.0, gtk::PositionType::Bottom, None);
            scale.set_sensitive(!t.muted);
            let pct = gtk::Label::builder().label(format!("{:.0}%", t.volume * 100.0)).width_chars(5).xalign(1.0).css_classes(["numeric", "dim-label"]).build();
            let reset = gtk::GestureClick::builder().button(1).build();
            let s = scale.clone();
            reset.connect_pressed(move |g, n, _, _| {
                if n == 2 {
                    s.set_value(100.0);
                    g.set_state(gtk::EventSequenceState::Claimed);
                }
            });
            pct.add_controller(reset);
            pct.set_tooltip_text(Some("Double-click to reset to 100%"));
            let w = Rc::downgrade(self);
            let (sc, p) = (scale.clone(), pct.clone());
            mute.connect_toggled(move |b| {
                let m = b.is_active();
                b.set_icon_name(icon(m));
                b.set_tooltip_text(Some(if m { "Unmute" } else { "Mute" }));
                sc.set_sensitive(!m);
                p.set_opacity(if m { 0.4 } else { 1.0 });
                if let Some(ed) = w.upgrade() {
                    ed.tracks.borrow_mut()[i].muted = m;
                    ed.apply_mix(i);
                    ed.touch();
                }
            });
            let w = Rc::downgrade(self);
            let p = pct.clone();
            scale.connect_value_changed(move |s| {
                let v = s.value();
                p.set_text(&format!("{v:.0}%"));
                if let Some(ed) = w.upgrade() {
                    ed.tracks.borrow_mut()[i].volume = v / 100.0;
                    ed.apply_mix(i);
                    ed.touch();
                }
            });
            row.append(&mute);
            row.append(&label);
            row.append(&scale);
            row.append(&pct);
            self.mixer.append(&row);
        }
    }

    fn apply_mix(&self, i: usize) {
        let t = self.tracks.borrow()[i].clone();
        if let Some(m) = self.mix.lock().unwrap().get_mut(i) {
            *m = (t.volume, t.muted);
        }
        if let Some(p) = self.playback.borrow().as_ref() {
            if let Some(v) = p.pipeline.by_name(&format!("vol{i}")) {
                v.set_property("volume", t.volume);
                v.set_property("mute", t.muted);
            }
        }
    }

    // ---- playback

    fn stop(&self) {
        if let Some(p) = self.playback.borrow_mut().take() {
            let _ = p.pipeline.set_state(gst::State::Null);
        }
        self.playing.set(false);
        self.pending.set(None);
        self.play_btn.set_icon_name("media-playback-start-symbolic");
    }

    fn load_source(self: &Rc<Self>, src: usize, at: f64, play: bool) {
        self.stop();
        let Some(s) = self.sources.borrow().get(src).cloned() else { return };
        let Some(pipeline) = self.build_pipeline(&s) else {
            self.toast("Can't play this clip");
            return;
        };
        let w = Rc::downgrade(self);
        let Ok(watch) = pipeline.bus().unwrap().add_watch_local(move |_, msg| {
            let Some(ed) = w.upgrade() else { return glib::ControlFlow::Break };
            match msg.view() {
                gst::MessageView::AsyncDone(_) => ed.on_ready(),
                gst::MessageView::Eos(_) => ed.next_segment(),
                gst::MessageView::Error(e) => {
                    ed.toast(&format!("Playback error: {}", e.error()));
                    ed.stop();
                }
                _ => {}
            }
            glib::ControlFlow::Continue
        }) else {
            return;
        };
        self.pending.set(Some((at, play)));
        let _ = pipeline.set_state(gst::State::Paused);
        *self.playback.borrow_mut() = Some(Playback { src, pipeline, _watch: watch, ready: false });
        self.playing.set(play);
        self.play_btn.set_icon_name(if play { "media-playback-pause-symbolic" } else { "media-playback-start-symbolic" });
    }

    /// uridecodebin → scaled RGBA frames to the picture, and every audio stream through its own volume
    /// into one mixer.
    fn build_pipeline(&self, s: &Source) -> Option<gst::Pipeline> {
        let (mut pw, mut ph) = (s.width.max(2), s.height.max(2));
        if pw > 1280 || ph > 720 {
            let k = (1280.0 / pw as f64).min(720.0 / ph as f64);
            pw = ((pw as f64 * k / 2.0).round() as u32 * 2).max(2);
            ph = ((ph as f64 * k / 2.0).round() as u32 * 2).max(2);
        }
        let pipeline = gst::Pipeline::new();
        let make = |f: &str| gst::ElementFactory::make(f).build().ok();
        let dec = gst::ElementFactory::make("uridecodebin").property("uri", gio::File::for_path(&s.path).uri().as_str()).build().ok()?;
        let (vq, conv, scale) = (make("queue")?, make("videoconvert")?, make("videoscale")?);
        let caps = gst::Caps::builder("video/x-raw").field("format", "RGBA").field("width", pw as i32).field("height", ph as i32).field("pixel-aspect-ratio", gst::Fraction::new(1, 1)).build();
        let sink = gst_app::AppSink::builder().caps(&caps).max_buffers(2).drop(true).sync(true).build();
        pipeline.add_many([&dec, &vq, &conv, &scale, sink.upcast_ref()]).ok()?;
        gst::Element::link_many([&vq, &conv, &scale, sink.upcast_ref()]).ok()?;
        // Paused pipelines hand the frame over as "preroll", playing ones as samples.
        let send = {
            let tx = self.frames.clone();
            move |sample: gst::Sample| {
                if let Some(buf) = sample.buffer() {
                    if let Ok(map) = buf.map_readable() {
                        let n = (pw * ph * 4) as usize;
                        if map.len() >= n {
                            let _ = tx.try_send(Frame { w: pw as i32, h: ph as i32, data: glib::Bytes::from(&map[..n]) });
                        }
                    }
                }
            }
        };
        let send2 = send.clone();
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    send(sink.pull_sample().map_err(|_| gst::FlowError::Eos)?);
                    Ok(gst::FlowSuccess::Ok)
                })
                .new_preroll(move |sink| {
                    send2(sink.pull_preroll().map_err(|_| gst::FlowError::Eos)?);
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        let weak = pipeline.downgrade();
        let mix = self.mix.clone();
        let ids = s.audio_ids.clone();
        let counter = Arc::new(AtomicUsize::new(0));
        dec.connect_pad_added(move |_, pad| {
            let Some(pipeline) = weak.upgrade() else { return };
            let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
            let kind = caps.structure(0).map(|s| s.name().to_string()).unwrap_or_default();
            if kind.starts_with("video/") {
                let sinkpad = vq.static_pad("sink").unwrap();
                if !sinkpad.is_linked() {
                    let _ = pad.link(&sinkpad);
                }
                return;
            }
            if !kind.starts_with("audio/") {
                return;
            }
            // The stream id ends in the MP4 track id; map it to the track's position among audio streams.
            let idx = pad
                .stream_id()
                .and_then(|id| id.rsplit('/').next().and_then(|t| t.parse::<u32>().ok()))
                .and_then(|tid| ids.iter().position(|i| *i == tid))
                .unwrap_or_else(|| counter.fetch_add(1, Ordering::SeqCst));
            let mixer = match pipeline.by_name("mix") {
                Some(m) => m,
                None => {
                    let (Ok(m), Ok(c), Ok(out)) = (
                        gst::ElementFactory::make("audiomixer").name("mix").build(),
                        gst::ElementFactory::make("audioconvert").build(),
                        // Headless tests must not play sound on the owner's speakers.
                        if std::env::var_os("CLIPS_SILENT").is_some() {
                            gst::ElementFactory::make("fakesink").property("sync", true).build()
                        } else {
                            gst::ElementFactory::make("autoaudiosink").build()
                        },
                    ) else {
                        return;
                    };
                    if pipeline.add_many([&m, &c, &out]).is_err() || gst::Element::link_many([&m, &c, &out]).is_err() {
                        return;
                    }
                    for e in [&out, &c, &m] {
                        let _ = e.sync_state_with_parent();
                    }
                    m
                }
            };
            let (vol, muted) = mix.lock().unwrap().get(idx).copied().unwrap_or((1.0, false));
            let elems: Option<Vec<gst::Element>> = ["queue", "audioconvert", "audioresample"].iter().map(|f| gst::ElementFactory::make(f).build().ok()).collect();
            let Some(mut elems) = elems else { return };
            // Same format for every track, so two tracks starting at once both link to the mixer.
            let Ok(caps) = gst::ElementFactory::make("capsfilter").property("caps", crate::media::mix_caps()).build() else { return };
            elems.push(caps);
            let Ok(v) = gst::ElementFactory::make("volume").name(format!("vol{idx}")).property("volume", vol).property("mute", muted).build() else { return };
            elems.push(v);
            if pipeline.add_many(&elems).is_err() || gst::Element::link_many(&elems).is_err() || elems.last().unwrap().link(&mixer).is_err() {
                return;
            }
            for e in elems.iter().rev() {
                let _ = e.sync_state_with_parent();
            }
            let _ = pad.link(&elems[0].static_pad("sink").unwrap());
        });
        Some(pipeline)
    }

    fn on_ready(self: &Rc<Self>) {
        let Some((at, play)) = self.pending.take() else { return };
        let b = self.playback.borrow();
        let Some(p) = b.as_ref() else { return };
        let _ = p.pipeline.seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE, gst::ClockTime::from_nseconds((at.max(0.0) * 1e9) as u64));
        if play {
            let _ = p.pipeline.set_state(gst::State::Playing);
        }
        drop(b);
        if let Some(p) = self.playback.borrow_mut().as_mut() {
            p.ready = true;
        }
    }

    fn total(&self) -> f64 {
        self.segs.borrow().iter().map(Segment::len).sum()
    }

    fn seg_start(&self, k: usize) -> f64 {
        self.segs.borrow().iter().take(k).map(Segment::len).sum()
    }

    /// Segment index and source time for a timeline time.
    fn locate(&self, t: f64) -> Option<(usize, f64)> {
        let segs = self.segs.borrow();
        let mut acc = 0.0;
        for (k, s) in segs.iter().enumerate() {
            if t < acc + s.len() || k + 1 == segs.len() {
                return Some((k, s.start + (t - acc).clamp(0.0, s.len())));
            }
            acc += s.len();
        }
        None
    }

    /// Move the playhead to timeline time `t`.
    fn seek(self: &Rc<Self>, t: f64, flags: gst::SeekFlags) {
        let t = t.clamp(0.0, self.total());
        self.pos.set(t);
        self.refresh_time();
        self.timeline.queue_draw();
        let Some((k, src_t)) = self.locate(t) else {
            self.stop();
            return;
        };
        self.cur.set(k);
        let src = self.segs.borrow()[k].src;
        let play = self.playing.get();
        let same = self.playback.borrow().as_ref().map(|p| (p.src == src, p.ready));
        match same {
            Some((true, true)) => {
                if let Some(p) = self.playback.borrow().as_ref() {
                    let _ = p.pipeline.seek_simple(gst::SeekFlags::FLUSH | flags, gst::ClockTime::from_nseconds((src_t * 1e9) as u64));
                }
            }
            Some((true, false)) => self.pending.set(Some((src_t, play))),
            _ => self.load_source(src, src_t, play),
        }
    }

    /// Skip `secs` from the playhead (full-screen arrow keys).
    pub fn nudge(self: &Rc<Self>, secs: f64) {
        self.seek(self.pos.get() + secs, gst::SeekFlags::ACCURATE);
    }

    /// Give the keyboard back to the editor (after full screen).
    pub fn focus(&self) {
        self.timeline.grab_focus();
    }

    pub fn toggle_play(self: &Rc<Self>) {
        if self.segs.borrow().is_empty() {
            return;
        }
        if self.playing.get() {
            self.playing.set(false);
            if let Some(p) = self.playback.borrow().as_ref() {
                let _ = p.pipeline.set_state(gst::State::Paused);
            }
            self.play_btn.set_icon_name("media-playback-start-symbolic");
            return;
        }
        self.playing.set(true);
        self.play_btn.set_icon_name("media-playback-pause-symbolic");
        if self.pos.get() >= self.total() - 0.05 {
            self.seek(0.0, gst::SeekFlags::ACCURATE);
        }
        let ready = self.playback.borrow().as_ref().map(|p| p.ready);
        match ready {
            Some(true) => {
                if let Some(p) = self.playback.borrow().as_ref() {
                    let _ = p.pipeline.set_state(gst::State::Playing);
                }
            }
            Some(false) => {
                if let Some((t, _)) = self.pending.take() {
                    self.pending.set(Some((t, true)));
                }
            }
            None => self.seek(self.pos.get(), gst::SeekFlags::ACCURATE),
        }
    }

    /// The current piece ended: carry on with the next one, or stop at the end.
    fn next_segment(self: &Rc<Self>) {
        let k = self.cur.get();
        let (seg, next) = {
            let segs = self.segs.borrow();
            (segs.get(k).copied(), segs.get(k + 1).copied())
        };
        let (Some(seg), Some(next)) = (seg, next) else {
            self.playing.set(false);
            if let Some(p) = self.playback.borrow().as_ref() {
                let _ = p.pipeline.set_state(gst::State::Paused);
            }
            self.play_btn.set_icon_name("media-playback-start-symbolic");
            self.pos.set(self.total());
            self.refresh_time();
            self.timeline.queue_draw();
            return;
        };
        self.cur.set(k + 1);
        // A split leaves the next piece right where this one ends: just keep playing.
        if next.src == seg.src && (next.start - seg.end).abs() < 0.03 {
            return;
        }
        self.seek(self.seg_start(k + 1), gst::SeekFlags::ACCURATE);
    }

    fn tick(self: &Rc<Self>) {
        if self.unsaved.get().is_some_and(|t| t.elapsed() > Duration::from_millis(500)) {
            self.save_edit();
        }
        if !self.playing.get() || self.pending.get().is_some() {
            return;
        }
        let t = self.playback.borrow().as_ref().filter(|p| p.ready).and_then(|p| p.pipeline.query_position::<gst::ClockTime>()).map(|c| c.nseconds() as f64 / 1e9);
        let Some(t) = t else { return };
        let k = self.cur.get();
        let Some(seg) = self.segs.borrow().get(k).copied() else { return };
        if t >= seg.end - 0.012 {
            self.next_segment();
            return;
        }
        self.pos.set(self.seg_start(k) + (t - seg.start).max(0.0));
        self.refresh_time();
        self.timeline.queue_draw();
    }

    fn refresh_time(&self) {
        self.time_label.set_text(&format!("{}  /  {}", fmt_time(self.pos.get()), fmt_time(self.total())));
    }

    // ---- editing

    fn snapshot(&self) {
        self.undo.borrow_mut().push(self.segs.borrow().clone());
        self.redo.borrow_mut().clear();
        self.span.set(0.0);
    }

    fn changed(self: &Rc<Self>) {
        let n = self.segs.borrow().len();
        if self.selected.get().is_some_and(|s| s >= n) {
            self.selected.set(n.checked_sub(1));
        }
        self.pos.set(self.pos.get().min(self.total()));
        self.refresh_time();
        self.timeline.queue_draw();
        self.touch();
    }

    fn split(self: &Rc<Self>) {
        let t = self.pos.get();
        let Some((k, src_t)) = self.locate(t) else { return };
        let seg = self.segs.borrow()[k];
        if src_t - seg.start < 0.1 || seg.end - src_t < 0.1 {
            self.toast("Move the playhead inside a piece to split it");
            return;
        }
        self.snapshot();
        {
            let mut segs = self.segs.borrow_mut();
            segs[k].end = src_t;
            segs.insert(k + 1, Segment { src: seg.src, start: src_t, end: seg.end });
        }
        self.selected.set(Some(k + 1));
        self.cur.set(k + 1);
        self.changed();
    }

    fn delete(self: &Rc<Self>) {
        let k = self.selected.get().or_else(|| self.locate(self.pos.get()).map(|l| l.0));
        let Some(k) = k else { return };
        if self.segs.borrow().len() <= 1 {
            self.toast("The last piece can't be deleted");
            return;
        }
        self.snapshot();
        self.segs.borrow_mut().remove(k);
        self.selected.set(None);
        self.changed();
        self.seek(self.seg_start(k.min(self.segs.borrow().len() - 1)), gst::SeekFlags::ACCURATE);
    }

    fn move_piece(self: &Rc<Self>, delta: i64) {
        let Some(k) = self.selected.get() else {
            self.toast("Click a piece first");
            return;
        };
        let n = self.segs.borrow().len() as i64;
        let j = k as i64 + delta;
        if !(0..n).contains(&j) {
            return;
        }
        self.snapshot();
        self.segs.borrow_mut().swap(k, j as usize);
        self.selected.set(Some(j as usize));
        self.changed();
        self.seek(self.seg_start(j as usize), gst::SeekFlags::ACCURATE);
    }

    fn undo_redo(self: &Rc<Self>, undo: bool) {
        let (from, to) = if undo { (&self.undo, &self.redo) } else { (&self.redo, &self.undo) };
        let Some(prev) = from.borrow_mut().pop() else { return };
        to.borrow_mut().push(self.segs.borrow().clone());
        *self.segs.borrow_mut() = prev;
        self.span.set(0.0);
        self.selected.set(None);
        self.changed();
        self.seek(self.pos.get(), gst::SeekFlags::ACCURATE);
    }

    fn add_clips(self: &Rc<Self>) {
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("Videos"));
        filter.add_mime_type("video/*");
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        let start = self.sources.borrow().first().and_then(|s| s.path.parent().map(Path::to_path_buf));
        let mut b = gtk::FileDialog::builder().title("Add Clips").filters(&filters).modal(true);
        if let Some(d) = start {
            b = b.initial_folder(&gio::File::for_path(d));
        }
        let w = Rc::downgrade(self);
        let root = self.page.root().and_downcast::<gtk::Window>();
        b.build().open_multiple(root.as_ref(), gio::Cancellable::NONE, move |res| {
            let Some(ed) = w.upgrade() else { return };
            let Ok(files) = res else { return };
            let paths: Vec<PathBuf> = files.iter::<gio::File>().filter_map(|f| f.ok()?.path()).collect();
            ed.add_paths(paths);
        });
    }

    fn add_paths(self: &Rc<Self>, paths: Vec<PathBuf>) {
        self.snapshot();
        let n = self.append(&paths);
        if n == 0 {
            self.undo.borrow_mut().pop();
        } else {
            self.toast(&if n == 1 { "Clip added to the end".to_string() } else { format!("{n} clips added to the end") });
        }
    }

    pub fn export(self: &Rc<Self>) {
        if self.segs.borrow().is_empty() {
            return;
        }
        if self.playing.get() {
            self.toggle_play();
        }
        let job = Job { sources: self.sources.borrow().clone(), segments: self.segs.borrow().clone(), tracks: self.tracks.borrow().clone() };
        let base = crate::clip::strip_trim_suffix(&self.name.borrow()).to_string();
        let edited = self.segs.borrow().len() > 1 || self.sources.borrow().len() > 1 || self.segs.borrow().first().is_some_and(|s| s.start > 0.05 || (self.sources.borrow()[s.src].duration - s.end) > 0.05);
        let name = if edited { format!("{base} (edit)") } else { base };
        export::dialog(&self.page, job, name, self.settings.clone(), self.save_settings.clone(), self.on_export.clone());
    }

    fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::builder().title(text).timeout(3).build());
    }

    // ---- timeline drawing and input

    fn layout(&self, width: f64) -> Vec<Span> {
        let segs = self.segs.borrow();
        let sources = self.sources.borrow();
        if let Some(Drag::Trim { seg: k, left, orig, pps, base, .. }) = self.drag.borrow().as_ref() {
            let (k, left, pps) = (*k, *left, *pps);
            let s = segs[k];
            let shift = if left { (s.start - orig.start) * pps } else { (s.end - orig.end) * pps };
            let at = |t: f64| base[k].x0 + (t - orig.start) * pps;
            return base
                .iter()
                .enumerate()
                .map(|(i, b)| {
                    if i == k {
                        // At the timeline's ends, show all the footage the handle can reach (between pieces the
                        // neighbour is in the way, so nothing extra).
                        let n = base.len();
                        let (t0, t1) = if left { (if k == 0 { 0.0 } else { s.start }, b.t1) } else { (b.t0, if k + 1 == n { sources[s.src].duration } else { s.end }) };
                        Span { x0: at(s.start), x1: at(s.end), px0: at(t0), px1: at(t1), t0, t1 }
                    } else if (i < k) == left {
                        Span { x0: b.x0 + shift, x1: b.x1 + shift, px0: b.px0 + shift, px1: b.px1 + shift, ..*b }
                    } else {
                        *b
                    }
                })
                .collect();
        }
        let n = segs.len();
        let (Some(first), Some(last)) = (segs.first(), segs.last()) else { return vec![] };
        let total = self.total().max(0.001);
        // All cut-off footage before the first piece and after the last one stays in view, dimmed, so a trim
        // never rescales the timeline and the footage can be dragged back in.
        let head = first.start;
        let tail = (sources[last.src].duration - last.end).max(0.0);
        let pps = (width - 2.0 * PAD - GAP * (n - 1) as f64).max(1.0) / (total + head + tail).max(self.span.get());
        let mut x = PAD + head * pps;
        segs.iter()
            .enumerate()
            .map(|(i, s)| {
                let w = (s.len() * pps).max(2.0);
                let mut r = Span { x0: x, x1: x + w, px0: x, px1: x + w, t0: s.start, t1: s.end };
                if i == 0 {
                    r.px0 -= head * pps;
                    r.t0 -= head;
                }
                if i + 1 == n {
                    r.px1 += tail * pps;
                    r.t1 += tail;
                }
                x += w + GAP;
                r
            })
            .collect()
    }

    fn x_to_time(&self, x: f64, width: f64) -> (usize, f64) {
        let lay = self.layout(width);
        for (k, r) in lay.iter().enumerate() {
            if x < r.x1 + GAP / 2.0 || k + 1 == lay.len() {
                let f = ((x - r.x0) / (r.x1 - r.x0).max(1.0)).clamp(0.0, 1.0);
                return (k, self.seg_start(k) + f * self.segs.borrow()[k].len());
            }
        }
        (0, 0.0)
    }

    fn time_to_x(&self, t: f64, width: f64) -> f64 {
        let lay = self.layout(width);
        let Some((k, src_t)) = self.locate(t) else { return PAD };
        let seg = self.segs.borrow()[k];
        let r = lay[k];
        r.x0 + (src_t - seg.start) / seg.len().max(0.001) * (r.x1 - r.x0)
    }

    fn draw(&self, cr: &cairo::Context, width: f64, height: f64) {
        let (y0, h) = (8.0, height - 16.0);
        let lay = self.layout(width);
        let segs = self.segs.borrow();
        let sources = self.sources.borrow();
        let strips = self.strips.borrow();
        // Film frames keep their shape: each slot shows the strip frame nearest its moment in `t0..t1`,
        // spread over `px0..px1`.
        let paint_strip = |strip: &cairo::ImageSurface, dur: f64, px0: f64, px1: f64, t0: f64, t1: f64| {
            let (tile_w, tile_h) = (STRIP_TILE.0 as f64, STRIP_TILE.1 as f64);
            let n = (strip.width() as f64 / tile_w).floor().max(1.0);
            let k = h / tile_h;
            let slot = tile_w * k;
            let w = (px1 - px0).max(1.0);
            let mut x = px0;
            while x < px1 {
                let t = t0 + ((x + slot / 2.0 - px0) / w).clamp(0.0, 1.0) * (t1 - t0);
                let tile = (t / dur.max(0.001) * n).floor().clamp(0.0, n - 1.0);
                cr.save().ok();
                cr.rectangle(x, y0, slot + 0.5, h);
                cr.clip();
                cr.translate(x - tile * tile_w * k, y0);
                cr.scale(k, k);
                cr.set_source_surface(strip, 0.0, 0.0).ok();
                cr.source().set_filter(cairo::Filter::Good);
                cr.paint().ok();
                cr.restore().ok();
                x += slot;
            }
        };
        let strip_of = |seg: &Segment| strips.get(seg.src).and_then(|s| s.as_ref()).zip(sources.get(seg.src));
        // Cut-off footage, dimmed, underneath all pieces.
        for (seg, r) in segs.iter().zip(&lay) {
            if r.px0 < r.x0 - 0.5 || r.px1 > r.x1 + 0.5 {
                let strip = strip_of(seg);
                cr.save().ok();
                rounded(cr, r.px0, y0, r.px1 - r.px0, h, 8.0);
                cr.clip();
                cr.set_source_rgba(1.0, 1.0, 1.0, 0.08);
                cr.paint().ok();
                if let Some((strip, src)) = strip {
                    paint_strip(strip, src.duration, r.px0, r.px1, r.t0, r.t1);
                }
                cr.set_source_rgba(0.0, 0.0, 0.0, 0.62);
                cr.paint().ok();
                cr.restore().ok();
            }
        }
        for (k, (seg, r)) in segs.iter().zip(&lay).enumerate() {
            let (x0, w) = (r.x0, r.x1 - r.x0);
            let strip = strip_of(seg);
            cr.save().ok();
            rounded(cr, x0, y0, w, h, 8.0);
            cr.clip();
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.08);
            cr.paint().ok();
            if let Some((strip, src)) = strip {
                paint_strip(strip, src.duration, r.px0, r.px1, r.t0, r.t1);
            }
            cr.restore().ok();
            if self.selected.get() != Some(k) {
                cr.save().ok();
                rounded(cr, x0, y0, w, h, 8.0);
                cr.set_source_rgba(0.0, 0.0, 0.0, 0.18);
                cr.fill().ok();
                cr.restore().ok();
            }
        }
        // Selected piece: a yellow frame with grab handles at both ends.
        if let Some(k) = self.selected.get().filter(|k| *k < lay.len()) {
            let (x0, x1) = (lay[k].x0, lay[k].x1);
            let (r, g, b) = YELLOW;
            cr.set_source_rgb(r, g, b);
            cr.set_line_width(3.0);
            rounded(cr, x0 - HANDLE + 1.5, y0 - 1.5, x1 - x0 + 2.0 * HANDLE - 3.0, h + 3.0, 9.0);
            cr.stroke().ok();
            for (hx, left) in [(x0 - HANDLE, true), (x1, false)] {
                rounded(cr, hx, y0 - 3.0, HANDLE, h + 6.0, 4.0);
                cr.fill().ok();
                cr.set_source_rgba(0.0, 0.0, 0.0, 0.75);
                cr.set_line_width(2.0);
                let cx = hx + HANDLE / 2.0;
                let cy = y0 + h / 2.0;
                let d = if left { 2.0 } else { -2.0 };
                cr.move_to(cx + d, cy - 6.0);
                cr.line_to(cx - d, cy);
                cr.line_to(cx + d, cy + 6.0);
                cr.stroke().ok();
                cr.set_source_rgb(r, g, b);
            }
        }
        if segs.is_empty() {
            return;
        }
        drop(segs);
        // Playhead.
        let x = self.time_to_x(self.pos.get(), width).round() + 0.5;
        cr.set_line_cap(cairo::LineCap::Round);
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.45);
        cr.set_line_width(4.0);
        cr.move_to(x, 3.0);
        cr.line_to(x, height - 3.0);
        cr.stroke().ok();
        cr.set_source_rgb(1.0, 1.0, 1.0);
        cr.set_line_width(2.0);
        cr.move_to(x, 3.0);
        cr.line_to(x, height - 3.0);
        cr.stroke().ok();
    }

    fn handle_at(&self, x: f64, width: f64) -> Option<(usize, bool)> {
        let k = self.selected.get()?;
        let r = *self.layout(width).get(k)?;
        let (x0, x1) = (r.x0, r.x1);
        // Generous grab areas: the drawn handle plus a few pixels into the piece.
        if (x0 - HANDLE - 6.0..=x0 + 8.0).contains(&x) {
            Some((k, true))
        } else if (x1 - 8.0..=x1 + HANDLE + 6.0).contains(&x) {
            Some((k, false))
        } else {
            None
        }
    }

    fn press(self: &Rc<Self>, x: f64) {
        self.timeline.grab_focus();
        let width = self.timeline.width() as f64;
        if let Some((k, left)) = self.handle_at(x, width) {
            let orig = self.segs.borrow()[k];
            let dur = self.sources.borrow()[orig.src].duration;
            let base = self.layout(width);
            let b = base[k];
            let pps = (b.x1 - b.x0) / orig.len().max(0.001);
            // The handle can travel to the timeline's ends (the rest of the timeline makes way).
            let (lo, hi) = if left { ((orig.start - (b.x0 - PAD) / pps).max(0.0), orig.end - 0.2) } else { (orig.start + 0.2, (orig.end + (width - PAD - b.x1) / pps).min(dur)) };
            self.snapshot();
            *self.drag.borrow_mut() = Some(Drag::Trim { seg: k, left, orig, pps, base, lo, hi });
            if self.playing.get() {
                self.toggle_play();
            }
            self.timeline.queue_draw();
        } else {
            let (k, t) = self.x_to_time(x, width);
            self.selected.set(Some(k));
            *self.drag.borrow_mut() = Some(Drag::Scrub);
            self.seek(t, gst::SeekFlags::ACCURATE);
        }
    }

    fn motion(self: &Rc<Self>, x: f64, dx: f64) {
        let d = self.drag.borrow().clone();
        match d {
            Some(Drag::Scrub) => {
                let (_, t) = self.x_to_time(x, self.timeline.width() as f64);
                self.seek(t, gst::SeekFlags::KEY_UNIT | gst::SeekFlags::SNAP_NEAREST);
            }
            Some(Drag::Trim { seg: k, left, orig, pps, lo, hi, .. }) => {
                let at = {
                    let mut segs = self.segs.borrow_mut();
                    let s = &mut segs[k];
                    if left {
                        s.start = (orig.start + dx / pps).clamp(lo, hi);
                        s.start
                    } else {
                        s.end = (orig.end + dx / pps).clamp(lo, hi);
                        s.end
                    }
                };
                // Show the frame at the edge being dragged.
                let t = self.seg_start(k) + if left { 0.0 } else { (at - self.segs.borrow()[k].start - 0.02).max(0.0) };
                self.seek(t, gst::SeekFlags::KEY_UNIT | gst::SeekFlags::SNAP_NEAREST);
                self.changed();
            }
            None => {}
        }
    }

    fn release(self: &Rc<Self>) {
        let d = self.drag.borrow_mut().take();
        if let Some(Drag::Trim { pps, .. }) = d {
            // Keep the scale the trim was made at.
            let n = self.segs.borrow().len();
            self.span.set((self.timeline.width() as f64 - 2.0 * PAD - GAP * n.saturating_sub(1) as f64).max(1.0) / pps);
        }
        if let Some(Drag::Trim { seg, orig, .. }) = d {
            if self.segs.borrow().get(seg) == Some(&orig) {
                self.undo.borrow_mut().pop();
            }
        }
        self.seek(self.pos.get(), gst::SeekFlags::ACCURATE);
    }

    fn install_input(self: &Rc<Self>) {
        let drag = gtk::GestureDrag::new();
        let w = Rc::downgrade(self);
        drag.connect_drag_begin(move |g, x, _| {
            let Some(ed) = w.upgrade() else { return };
            ed.press(x);
            g.set_state(gtk::EventSequenceState::Claimed);
        });
        let w = Rc::downgrade(self);
        drag.connect_drag_update(move |g, dx, _| {
            let Some(ed) = w.upgrade() else { return };
            let Some((sx, _)) = g.start_point() else { return };
            ed.motion(sx + dx, dx);
        });
        let w = Rc::downgrade(self);
        drag.connect_drag_end(move |_, _, _| {
            if let Some(ed) = w.upgrade() {
                ed.release();
            }
        });
        self.timeline.add_controller(drag);

        // Resize cursor over the handles.
        let motion = gtk::EventControllerMotion::new();
        let w = Rc::downgrade(self);
        motion.connect_motion(move |_, x, _| {
            let Some(ed) = w.upgrade() else { return };
            let over = ed.handle_at(x, ed.timeline.width() as f64).is_some() || matches!(*ed.drag.borrow(), Some(Drag::Trim { .. }));
            ed.timeline.set_cursor_from_name(Some(if over { "ew-resize" } else { "pointer" }));
        });
        self.timeline.add_controller(motion);

        // Drop clips (from Files or the library) to join them on.
        let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        let w = Rc::downgrade(self);
        drop.connect_drop(move |_, value, _, _| {
            let Some(ed) = w.upgrade() else { return false };
            let Ok(list) = value.get::<gdk::FileList>() else { return false };
            let paths: Vec<PathBuf> = list.files().iter().filter_map(|f| f.path()).collect();
            // Dropping a clip onto itself in the same window does nothing useful.
            if paths.is_empty() {
                return false;
            }
            ed.add_paths(paths);
            true
        });
        self.page.add_controller(drop);
    }

    fn install_actions(self: &Rc<Self>) {
        let group = gio::SimpleActionGroup::new();
        let add = |name: &str, f: fn(&Rc<Editor>)| {
            let a = gio::SimpleAction::new(name, None);
            let w = Rc::downgrade(self);
            a.connect_activate(move |_, _| {
                if let Some(ed) = w.upgrade() {
                    f(&ed);
                }
            });
            group.add_action(&a);
        };
        add("play", |e| e.toggle_play());
        add("split", |e| e.split());
        add("delete", |e| e.delete());
        add("move-left", |e| e.move_piece(-1));
        add("move-right", |e| e.move_piece(1));
        add("undo", |e| e.undo_redo(true));
        add("redo", |e| e.undo_redo(false));
        add("revert", |e| e.revert());
        add("add", |e| e.add_clips());
        add("export", |e| e.export());
        add("back-1", |e| e.seek(e.pos.get() - 1.0, gst::SeekFlags::ACCURATE));
        add("fwd-1", |e| e.seek(e.pos.get() + 1.0, gst::SeekFlags::ACCURATE));
        add("back-5", |e| e.seek(e.pos.get() - 5.0, gst::SeekFlags::ACCURATE));
        add("fwd-5", |e| e.seek(e.pos.get() + 5.0, gst::SeekFlags::ACCURATE));
        add("home", |e| e.seek(0.0, gst::SeekFlags::ACCURATE));
        add("end", |e| e.seek(e.total(), gst::SeekFlags::ACCURATE));
        self.page.insert_action_group("ed", Some(&group));

        let keys = gtk::ShortcutController::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        for (trigger, action) in [
            ("space", "ed.play"),
            ("k", "ed.play"),
            ("s", "ed.split"),
            ("Delete", "ed.delete"),
            ("BackSpace", "ed.delete"),
            ("<Alt>Left", "ed.move-left"),
            ("<Alt>Right", "ed.move-right"),
            ("<Control>z", "ed.undo"),
            ("<Control><Shift>z", "ed.redo"),
            ("<Control>y", "ed.redo"),
            ("<Control>e", "ed.export"),
            ("Left", "ed.back-1"),
            ("Right", "ed.fwd-1"),
            ("j", "ed.back-5"),
            ("l", "ed.fwd-5"),
            ("<Shift>Left", "ed.back-5"),
            ("<Shift>Right", "ed.fwd-5"),
            ("Home", "ed.home"),
            ("End", "ed.end"),
            ("Escape", "navigation.pop"),
            ("f", "win.fullscreen"),
            ("F11", "win.fullscreen"),
        ] {
            keys.add_shortcut(gtk::Shortcut::new(gtk::ShortcutTrigger::parse_string(trigger), Some(gtk::NamedAction::new(action))));
        }
        self.page.add_controller(keys);
    }
}

impl Editor {
    /// Headless test (CLIPS_EDITOR_DEMO=<second clip>): split twice, delete the middle, join a clip,
    /// select a piece, then play across a cut and report what happened on stderr.
    pub fn demo(self: &Rc<Self>, other: PathBuf) {
        self.seek(20.0, gst::SeekFlags::ACCURATE);
        self.split();
        self.seek(40.0, gst::SeekFlags::ACCURATE);
        self.split();
        self.selected.set(Some(1));
        self.delete();
        self.add_paths(vec![other]);
        {
            let segs = self.segs.borrow();
            eprintln!("demo: pieces {:?}", segs.iter().map(|s| (s.src, (s.start * 10.0).round() / 10.0, (s.end * 10.0).round() / 10.0)).collect::<Vec<_>>());
        }
        self.selected.set(Some(1));
        self.seek(18.5, gst::SeekFlags::ACCURATE);
        let w = Rc::downgrade(self);
        glib::timeout_add_local_once(Duration::from_millis(800), move || {
            let Some(ed) = w.upgrade() else { return };
            ed.toggle_play();
            let w = Rc::downgrade(&ed);
            glib::timeout_add_local_once(Duration::from_millis(3000), move || {
                let Some(ed) = w.upgrade() else { return };
                let vols: Vec<String> = (0..4)
                    .filter_map(|i| ed.playback.borrow().as_ref()?.pipeline.by_name(&format!("vol{i}")).map(|_| format!("vol{i}")))
                    .collect();
                eprintln!("demo: after 3 s playing from 18.5: piece {} at {:.2} s, playing={}, audio branches {:?}", ed.cur.get(), ed.pos.get(), ed.playing.get(), vols);
                ed.toggle_play();
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(name: &str, duration: f64) -> Source {
        Source { path: name.into(), duration, width: 1920, height: 1080, fps: 60.0, audio: 2, audio_ids: vec![], audio_tags: vec![] }
    }

    fn track(volume: f64, muted: bool) -> Track {
        Track { name: String::new(), volume, muted }
    }

    #[test]
    fn an_untouched_clip_has_no_edit() {
        let (src, seg) = ([source("a.mp4", 60.0)], [Segment { src: 0, start: 0.0, end: 60.0 }]);
        assert_eq!(to_edit(&src, &seg, &[track(1.0, false), track(1.0, false)]), None);
        assert!(to_edit(&src, &seg, &[track(1.0, false), track(0.4, false)]).is_some());
        assert!(to_edit(&src, &[Segment { src: 0, start: 2.0, end: 60.0 }], &[track(1.0, false)]).is_some());
    }

    #[test]
    fn edits_survive_the_library_file() {
        // b was joined and cut out again; c stays.
        let src = [source("a.mp4", 60.0), source("b.mp4", 9.0), source("c.mp4", 30.0)];
        let segs = [Segment { src: 2, start: 1.0, end: 4.5 }, Segment { src: 0, start: 10.25, end: 20.0 }];
        let edit = to_edit(&src, &segs, &[track(0.5, false), track(1.0, true)]).unwrap();
        let edit: Edit = serde_json::from_str(&serde_json::to_string(&edit).unwrap()).unwrap();
        assert_eq!(edit.joined, [PathBuf::from("c.mp4")]);
        assert_eq!(edit.sound, [(0.5, false), (1.0, true)]);
        let now = [source("a.mp4", 60.0), source("c.mp4", 30.0)];
        assert_eq!(to_segments(&edit, &[Some(0), Some(1)], &now), [Segment { src: 1, ..segs[0] }, segs[1]]);
        // The joined file is gone: the clip's own piece is still there.
        assert_eq!(to_segments(&edit, &[Some(0), None], &now[..1]), [segs[1]]);
    }
}

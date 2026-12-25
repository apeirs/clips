//! The main window: sidebar (library sections and games), clip grid, and player page.

use crate::clip::{self, ClipObject};
use crate::editor::Editor;
use crate::library::{self, Meta, Msg, Store};
use crate::thumb::Thumb;
use adw::prelude::*;
use gtk::{gdk, gio, glib, pango};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Instant;

#[derive(Clone, PartialEq)]
enum Section {
    All,
    Recent,
    Favorites,
    Unsorted,
    Hidden,
    Game(String),
}

impl Section {
    fn title(&self) -> String {
        match self {
            Section::All => "All Clips".into(),
            Section::Recent => "Recent".into(),
            Section::Favorites => "Favorites".into(),
            Section::Unsorted => "Unsorted".into(),
            Section::Hidden => "Hidden".into(),
            Section::Game(g) => g.clone(),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum SortKey {
    Date,
    Name,
    Duration,
    Size,
    Game,
}

impl SortKey {
    fn parse(s: &str) -> SortKey {
        match s {
            "name" => SortKey::Name,
            "duration" => SortKey::Duration,
            "size" => SortKey::Size,
            "game" => SortKey::Game,
            _ => SortKey::Date,
        }
    }
}

const RECENT_DAYS: i64 = 30;

struct State {
    store: Store,
    objects: HashMap<String, ClipObject>,
    section: Section,
    search: String,
    sort: SortKey,
    descending: bool,
    scanning: bool,
    rescan: bool,
    last_scan: Option<Instant>,
    /// Section for each sidebar row index (None for headings).
    rows: Vec<Option<Section>>,
    syncing_sidebar: bool,
    current: Option<ClipObject>,
    /// Game of the clip in the editor; exports are filed under it.
    edit_game: String,
    /// Games for exported files that the next scan will find.
    pending_games: HashMap<String, String>,
}

struct Player {
    page: adw::NavigationPage,
    video: gtk::Video,
    /// Where the video sits on the page; it moves to `full` for full screen.
    frame: gtk::Box,
    /// Main view or full-screen video.
    screens: gtk::Stack,
    full: gtk::Overlay,
    title: gtk::Label,
    meta: gtk::Label,
    favorite: gtk::Button,
}

pub struct Ui {
    state: Rc<RefCell<State>>,
    window: adw::ApplicationWindow,
    list: gio::ListStore,
    filter: gtk::CustomFilter,
    sorter: gtk::CustomSorter,
    sorted: gtk::SortListModel,
    sidebar: gtk::ListBox,
    split: adw::NavigationSplitView,
    nav: adw::NavigationView,
    title: gtk::Label,
    stats: gtk::Label,
    indexing: gtk::Box,
    indexing_label: gtk::Label,
    stack: gtk::Stack,
    search: gtk::SearchEntry,
    toasts: adw::ToastOverlay,
    player: Player,
    folders_refresh: RefCell<Option<Rc<dyn Fn()>>>,
    replay_icon: gtk::Image,
    replay_label: gtk::Label,
    editor: Rc<Editor>,
    /// Where the last arrow-key seek goes, so quick presses add up while it is under way.
    seek_target: std::cell::Cell<i64>,
    /// A recorder restart waiting for the settings to settle.
    recorder_apply: RefCell<Option<glib::SourceId>>,
}

fn matches_search(c: &ClipObject, q: &str) -> bool {
    q.is_empty() || [c.title(), c.subtitle(), c.game(), c.path()].iter().any(|s| s.to_lowercase().contains(q))
}

fn now() -> i64 {
    chrono::Local::now().timestamp()
}

pub fn build(app: &adw::Application) {
    let store = Store::load();
    let (w, h, maximized) = store.window.unwrap_or((1360, 860, false));
    // Never open bigger than the screen (Windows doesn't shrink a window that doesn't fit).
    let (w, h) = match gdk::Display::default().and_then(|d| d.monitors().item(0)).and_downcast::<gdk::Monitor>() {
        Some(m) => (w.min(m.geometry().width() - 40).max(360), h.min(m.geometry().height() - 80).max(360)),
        None => (w, h),
    };
    let state = Rc::new(RefCell::new(State {
        store,
        objects: HashMap::new(),
        section: Section::All,
        search: String::new(),
        sort: SortKey::Date,
        descending: true,
        scanning: false,
        rescan: false,
        last_scan: None,
        rows: Vec::new(),
        syncing_sidebar: false,
        current: None,
        edit_game: String::new(),
        pending_games: HashMap::new(),
    }));

    // ---- models
    let list = gio::ListStore::new::<ClipObject>();
    let st = state.clone();
    let filter = gtk::CustomFilter::new(move |o| {
        let c = o.downcast_ref::<ClipObject>().unwrap();
        let s = st.borrow();
        let in_section = match &s.section {
            Section::Hidden => c.hidden(),
            _ if c.hidden() => false,
            Section::All => true,
            Section::Recent => c.date() > now() - RECENT_DAYS * 86400,
            Section::Favorites => c.favorite(),
            Section::Unsorted => c.game().is_empty(),
            Section::Game(g) => c.game() == *g,
        };
        in_section && matches_search(c, &s.search)
    });
    let st = state.clone();
    let sorter = gtk::CustomSorter::new(move |a, b| {
        let (a, b) = (a.downcast_ref::<ClipObject>().unwrap(), b.downcast_ref::<ClipObject>().unwrap());
        let s = st.borrow();
        let ord = match s.sort {
            SortKey::Date => a.date().cmp(&b.date()),
            SortKey::Name => a.title().to_lowercase().cmp(&b.title().to_lowercase()),
            SortKey::Duration => a.duration().total_cmp(&b.duration()),
            SortKey::Size => a.size().cmp(&b.size()),
            SortKey::Game => {
                // Unknown games last, then newest first inside each game.
                let key = |c: &ClipObject| (c.game().is_empty(), c.game().to_lowercase());
                let o = key(a).cmp(&key(b)).then(b.date().cmp(&a.date()));
                return if s.descending { o.reverse() } else { o }.into();
            }
        }
        .then_with(|| a.date().cmp(&b.date()));
        if s.descending { ord.reverse() } else { ord }.into()
    });
    let filtered = gtk::FilterListModel::new(Some(list.clone()), Some(filter.clone()));
    let sorted = gtk::SortListModel::new(Some(filtered), Some(sorter.clone()));

    // ---- grid
    let late: Rc<RefCell<Option<std::rc::Weak<Ui>>>> = Rc::new(RefCell::new(None));
    let factory = gtk::SignalListItemFactory::new();
    let l = late.clone();
    factory.connect_setup(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let picture = gtk::Picture::builder().content_fit(gtk::ContentFit::Cover).can_shrink(true).build();
        let badge = gtk::Label::builder().halign(gtk::Align::End).valign(gtk::Align::End).margin_end(8).margin_bottom(8).css_classes(["badge"]).build();
        let star = gtk::Image::builder()
            .icon_name("starred-symbolic")
            .halign(gtk::Align::Start)
            .valign(gtk::Align::Start)
            .margin_start(9)
            .margin_top(9)
            .css_classes(["fav-star"])
            .build();
        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(&picture));
        overlay.add_overlay(&badge);
        overlay.add_overlay(&star);
        let frame = Thumb::new(&overlay);
        let label = |class: &str| {
            gtk::Label::builder().xalign(0.0).ellipsize(pango::EllipsizeMode::End).css_classes([class]).build()
        };
        let (title, sub) = (label("card-title"), label("card-sub"));
        let card = gtk::Box::new(gtk::Orientation::Vertical, 0);
        card.set_size_request(250, -1);
        card.append(&frame);
        card.append(&title);
        card.append(&sub);
        item.set_child(Some(&card));
        // Drag a card into Discord, a chat or a folder to share the file.
        let li = item.downgrade();
        crate::export::add_file_drag(&card, move || li.upgrade()?.item().and_downcast::<ClipObject>().map(|c| PathBuf::from(c.path())));
        let click = gtk::GestureClick::builder().button(gdk::BUTTON_SECONDARY).build();
        let (li, l) = (item.downgrade(), l.clone());
        click.connect_pressed(move |g, _, x, y| {
            let clip = li.upgrade().and_then(|i| i.item()).and_downcast::<ClipObject>();
            let ui = l.borrow().as_ref().and_then(|w| w.upgrade());
            if let (Some(card), Some(c), Some(u)) = (g.widget(), clip, ui) {
                g.set_state(gtk::EventSequenceState::Claimed);
                u.clip_menu(&card, &c, x, y);
            }
        });
        card.add_controller(click);
        let e = item.property_expression("item");
        e.chain_property::<ClipObject>("thumb-file").bind(&picture, "file", gtk::Widget::NONE);
        e.chain_property::<ClipObject>("duration-text").bind(&badge, "label", gtk::Widget::NONE);
        e.chain_property::<ClipObject>("favorite").bind(&star, "visible", gtk::Widget::NONE);
        e.chain_property::<ClipObject>("title").bind(&title, "label", gtk::Widget::NONE);
        e.chain_property::<ClipObject>("subtitle").bind(&sub, "label", gtk::Widget::NONE);
        e.chain_property::<ClipObject>("path").bind(&card, "tooltip-text", gtk::Widget::NONE);
    });
    let grid = gtk::GridView::new(Some(gtk::NoSelection::new(Some(sorted.clone()))), Some(factory));
    grid.set_max_columns(12);
    grid.set_single_click_activate(true);
    grid.add_css_class("clip-grid");
    let scroller = gtk::ScrolledWindow::builder().child(&grid).vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).build();

    let title = gtk::Label::builder().xalign(0.0).css_classes(["page-title"]).ellipsize(pango::EllipsizeMode::End).build();
    let stats = gtk::Label::builder().xalign(0.0).css_classes(["page-stats"]).build();
    let header_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
    header_box.add_css_class("page-header");
    header_box.append(&title);
    header_box.append(&stats);
    let grid_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    grid_box.append(&header_box);
    grid_box.append(&scroller);

    let add_btn = gtk::Button::builder().label("Add Folder…").halign(gtk::Align::Center).css_classes(["pill", "suggested-action"]).build();
    add_btn.set_action_name(Some("win.add-folder"));
    let empty = adw::StatusPage::builder()
        .icon_name("camera-video-symbolic")
        .title("No Clips Yet")
        .description("Add the folders where your recorder saves clips.")
        .child(&add_btn)
        .build();
    let no_results = adw::StatusPage::builder().icon_name("system-search-symbolic").title("No Clips Here").build();
    let stack = gtk::Stack::builder().transition_type(gtk::StackTransitionType::Crossfade).build();
    stack.add_named(&grid_box, Some("grid"));
    stack.add_named(&empty, Some("empty"));
    stack.add_named(&no_results, Some("none"));

    // ---- library header bar
    let search = gtk::SearchEntry::builder().placeholder_text("Search clips and games").width_request(340).build();
    let sort_menu = gio::Menu::new();
    let by = gio::Menu::new();
    for (label, key) in [("Date", "date"), ("Name", "name"), ("Duration", "duration"), ("File Size", "size"), ("Game", "game")] {
        by.append(Some(label), Some(&format!("win.sort::{key}")));
    }
    sort_menu.append_section(Some("Sort By"), &by);
    let order = gio::Menu::new();
    order.append(Some("Descending"), Some("win.order::desc"));
    order.append(Some("Ascending"), Some("win.order::asc"));
    sort_menu.append_section(None, &order);
    let sort_btn = gtk::MenuButton::builder().icon_name("view-sort-descending-symbolic").menu_model(&sort_menu).tooltip_text("Sort").build();
    let refresh_btn = gtk::Button::builder().icon_name("view-refresh-symbolic").tooltip_text("Rescan Folders (Ctrl+R)").action_name("win.refresh").build();
    let folders_btn = gtk::Button::builder().icon_name("folder-symbolic").tooltip_text("Library Folders (Ctrl+,)").action_name("win.folders").build();
    let spinner = adw::Spinner::new();
    let indexing_label = gtk::Label::builder().css_classes(["indexing"]).build();
    let indexing = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    indexing.append(&spinner);
    indexing.append(&indexing_label);
    indexing.set_visible(false);
    let lib_header = adw::HeaderBar::new();
    lib_header.set_title_widget(Some(&search));
    lib_header.pack_start(&indexing);
    lib_header.pack_end(&sort_btn);
    lib_header.pack_end(&refresh_btn);
    lib_header.pack_end(&folders_btn);
    let lib_view = adw::ToolbarView::new();
    lib_view.add_top_bar(&lib_header);
    lib_view.set_content(Some(&stack));
    let lib_page = adw::NavigationPage::builder().child(&lib_view).title("Clips").tag("library").build();

    // ---- player page
    let video = gtk::Video::builder().autoplay(true).vexpand(true).css_classes(["player-video"]).build();
    video.set_graphics_offload(gtk::GraphicsOffloadEnabled::Enabled);
    // Focusable, so the player page's keys (Esc, F, Delete…) work once a clip opens: otherwise the
    // focus stays on the grid card behind the page.
    video.set_focusable(true);
    let p_title = gtk::Label::builder().xalign(0.0).css_classes(["player-title"]).ellipsize(pango::EllipsizeMode::End).build();
    let p_meta = gtk::Label::builder().xalign(0.0).css_classes(["player-meta"]).ellipsize(pango::EllipsizeMode::End).build();
    let info = gtk::Box::new(gtk::Orientation::Vertical, 3);
    info.append(&p_title);
    info.append(&p_meta);
    info.set_hexpand(true);
    let grip = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    grip.add_css_class("drag-grip");
    grip.set_valign(gtk::Align::Center);
    grip.append(&gtk::Image::from_icon_name("document-send-symbolic"));
    grip.append(&gtk::Label::new(Some("Drag to Share")));
    grip.set_tooltip_text(Some("Drag this into Discord, a chat or a folder"));
    grip.set_cursor_from_name(Some("grab"));
    let edit_btn = gtk::Button::builder().css_classes(["pill", "suggested-action"]).action_name("win.edit").valign(gtk::Align::Center).tooltip_text("Cut, join, mix and export (E)").build();
    edit_btn.set_child(Some(&adw::ButtonContent::builder().icon_name("edit-cut-symbolic").label("Edit & Export").build()));
    let info_row = gtk::Box::new(gtk::Orientation::Horizontal, 16);
    info_row.add_css_class("player-info");
    info_row.append(&info);
    info_row.append(&grip);
    info_row.append(&edit_btn);
    let p_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    p_box.append(&video);
    p_box.append(&info_row);
    let btn = |icon: &str, tip: &str, action: &str| gtk::Button::builder().icon_name(icon).tooltip_text(tip).action_name(action).build();
    let p_menu = gio::Menu::new();
    p_menu.append(Some("Export…"), Some("win.export"));
    p_menu.append(Some("Set Game…"), Some("win.set-game"));
    p_menu.append(Some("Open With Default Player"), Some("win.open-external"));
    p_menu.append(Some("Hide / Unhide"), Some("win.hide"));
    p_menu.append(Some(if cfg!(windows) { "Move to Recycle Bin…" } else { "Move to Trash…" }), Some("win.trash"));
    let p_header = adw::HeaderBar::new();
    p_header.pack_start(&btn("media-skip-backward-symbolic", "Previous Clip (Ctrl+←)", "win.prev"));
    p_header.pack_start(&btn("media-skip-forward-symbolic", "Next Clip (Ctrl+→)", "win.next"));
    p_header.pack_end(&gtk::MenuButton::builder().icon_name("view-more-symbolic").menu_model(&p_menu).build());
    p_header.pack_end(&btn("folder-open-symbolic", "Show in Files", "win.reveal"));
    p_header.pack_end(&btn("edit-copy-symbolic", "Copy File", "win.copy"));
    p_header.pack_end(&btn("view-fullscreen-symbolic", "Full Screen (F)", "win.fullscreen"));
    let favorite = btn("non-starred-symbolic", "Favorite", "win.favorite");
    p_header.pack_end(&favorite);
    let p_view = adw::ToolbarView::new();
    p_view.add_top_bar(&p_header);
    p_view.set_content(Some(&p_box));
    let p_page = adw::NavigationPage::builder().child(&p_view).title("Clip").tag("player").build();
    let keys = gtk::ShortcutController::new();
    for (trigger, action) in [
        ("Escape", "navigation.pop"),
        ("Delete", "win.trash"),
        ("Page_Up", "win.prev"),
        ("Page_Down", "win.next"),
        ("e", "win.edit"),
        ("t", "win.edit"),
        ("f", "win.fullscreen"),
        ("F11", "win.fullscreen"),
        ("Left", "win.seek-back"),
        ("Right", "win.seek-forward"),
    ] {
        keys.add_shortcut(gtk::Shortcut::new(gtk::ShortcutTrigger::parse_string(trigger), Some(gtk::NamedAction::new(action))));
    }
    p_page.add_controller(keys);
    // Space plays/pauses even when a button (like Edit & Export after coming back) has focus.
    let play_keys = gtk::ShortcutController::new();
    play_keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    for trigger in ["space", "k"] {
        play_keys.add_shortcut(gtk::Shortcut::new(gtk::ShortcutTrigger::parse_string(trigger), Some(gtk::NamedAction::new("win.play-pause"))));
    }
    p_page.add_controller(play_keys);

    let nav = adw::NavigationView::new();
    nav.add(&lib_page);

    // ---- sidebar
    let sidebar = gtk::ListBox::new();
    sidebar.add_css_class("navigation-sidebar");
    let side_scroll = gtk::ScrolledWindow::builder().child(&sidebar).vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).build();
    let side_header = adw::HeaderBar::new();
    let side_view = adw::ToolbarView::new();
    side_view.add_top_bar(&side_header);
    side_view.set_content(Some(&side_scroll));
    let replay_icon = gtk::Image::from_icon_name("media-record-symbolic");
    let replay_label = gtk::Label::builder().xalign(0.0).hexpand(true).ellipsize(pango::EllipsizeMode::End).build();
    let replay_box = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    replay_box.append(&replay_icon);
    replay_box.append(&replay_label);
    replay_box.append(&gtk::Image::from_icon_name("go-next-symbolic"));
    let replay_btn = gtk::Button::builder().child(&replay_box).action_name("win.recording").css_classes(["flat", "replay-status"]).build();
    replay_btn.set_tooltip_text(Some("Recording settings"));
    side_view.add_bottom_bar(&replay_btn);
    let side_page = adw::NavigationPage::builder().child(&side_view).title("Clips").build();

    let split = adw::NavigationSplitView::new();
    split.set_sidebar(Some(&side_page));
    split.set_content(Some(&adw::NavigationPage::builder().child(&nav).title("Library").build()));
    split.set_min_sidebar_width(230.0);
    split.set_max_sidebar_width(290.0);

    // Full screen: just the video on black, a leave button that shows with the player's controls.
    let full = gtk::Overlay::builder().css_classes(["player-video"]).focusable(true).build();
    let leave = gtk::Button::builder().icon_name("view-restore-symbolic").tooltip_text("Leave Full Screen (Esc)").action_name("win.fullscreen").css_classes(["osd", "circular"]).build();
    let leave_reveal = gtk::Revealer::builder().child(&leave).transition_type(gtk::RevealerTransitionType::Crossfade).halign(gtk::Align::End).valign(gtk::Align::Start).margin_top(18).margin_end(18).build();
    full.add_overlay(&leave_reveal);
    let full_keys = gtk::ShortcutController::new();
    for (trigger, action) in [
        ("Escape", "win.fullscreen"),
        ("f", "win.fullscreen"),
        ("F11", "win.fullscreen"),
        ("space", "win.play-pause"),
        ("k", "win.play-pause"),
        ("Left", "win.seek-back"),
        ("Right", "win.seek-forward"),
        ("Page_Up", "win.prev"),
        ("Page_Down", "win.next"),
    ] {
        full_keys.add_shortcut(gtk::Shortcut::new(gtk::ShortcutTrigger::parse_string(trigger), Some(gtk::NamedAction::new(action))));
    }
    full.add_controller(full_keys);
    // The leave button shows while the mouse moves, like the player's own controls.
    let hide_at: Rc<RefCell<Option<glib::SourceId>>> = Rc::default();
    let motion = gtk::EventControllerMotion::new();
    let (r, hide) = (leave_reveal.clone(), hide_at.clone());
    motion.connect_motion(move |_, _, _| {
        r.set_reveal_child(true);
        if let Some(id) = hide.take() {
            id.remove();
        }
        let (r2, h2) = (r.clone(), hide.clone());
        *hide.borrow_mut() = Some(glib::timeout_add_local_once(std::time::Duration::from_millis(2500), move || {
            h2.take();
            r2.set_reveal_child(false);
        }));
    });
    full.add_controller(motion);
    let screens = gtk::Stack::builder().transition_type(gtk::StackTransitionType::Crossfade).transition_duration(150).build();
    screens.add_named(&split, Some("main"));
    screens.add_named(&full, Some("full"));

    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&screens));
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Clips")
        .default_width(w)
        .default_height(h)
        .maximized(maximized)
        .content(&toasts)
        .build();
    let bp = adw::Breakpoint::new(adw::BreakpointCondition::new_length(adw::BreakpointConditionLengthType::MaxWidth, 720.0, adw::LengthUnit::Sp));
    bp.add_setter(&split, "collapsed", Some(&true.to_value()));
    window.add_breakpoint(bp);

    // The editor remembers export choices in the library file and rescans after an export.
    let export_settings = Rc::new(RefCell::new(state.borrow().store.export.clone()));
    let (st, es) = (state.clone(), export_settings.clone());
    let save_export: Rc<dyn Fn()> = Rc::new(move || {
        let mut s = st.borrow_mut();
        s.store.export = es.borrow().clone();
        s.store.save();
    });
    let l = late.clone();
    let on_export: Rc<dyn Fn(PathBuf)> = Rc::new(move |path| {
        if let Some(u) = l.borrow().as_ref().and_then(|w| w.upgrade()) {
            {
                let mut s = u.state.borrow_mut();
                let game = s.edit_game.clone();
                if !game.is_empty() {
                    s.pending_games.insert(path.display().to_string(), game);
                }
            }
            u.scan();
        }
    });
    let st = state.clone();
    let on_edit: Rc<dyn Fn(&Path, Option<library::Edit>)> = Rc::new(move |path, edit| {
        let mut s = st.borrow_mut();
        if let Some(m) = s.store.clips.get_mut(path.to_string_lossy().as_ref()) {
            m.edit = edit;
            s.store.save();
        }
    });
    let editor = Editor::new(export_settings, save_export, on_export, on_edit);

    let ui = Rc::new(Ui {
        state,
        window: window.clone(),
        list,
        filter,
        sorter,
        sorted: sorted.clone(),
        sidebar: sidebar.clone(),
        split,
        nav: nav.clone(),
        title,
        stats,
        indexing,
        indexing_label,
        stack,
        search: search.clone(),
        toasts,
        player: Player { page: p_page, video: video.clone(), frame: p_box, screens, full, title: p_title, meta: p_meta, favorite },
        folders_refresh: RefCell::new(None),
        replay_icon,
        replay_label,
        editor,
        seek_target: std::cell::Cell::new(0),
        recorder_apply: RefCell::new(None),
    });
    *late.borrow_mut() = Some(Rc::downgrade(&ui));
    // Dragging the grip shares the clip that's open.
    let u = Rc::downgrade(&ui);
    crate::export::add_file_drag(&grip, move || u.upgrade()?.current().map(|c| PathBuf::from(c.path())));
    // So does dragging the video itself (clicks still pause, the seek bar still seeks).
    let u = Rc::downgrade(&ui);
    let u2 = Rc::downgrade(&ui);
    crate::export::add_file_drag_with_icon(
        &ui.player.video,
        move || u.upgrade()?.current().map(|c| PathBuf::from(c.path())),
        move || gdk::Texture::from_file(&u2.upgrade()?.current()?.thumb_file()?).ok(),
    );

    // ---- signals
    let u = ui.clone();
    grid.connect_activate(move |_, pos| {
        if let Some(c) = u.sorted.item(pos).and_downcast::<ClipObject>() {
            u.open(&c);
        }
    });
    let u = ui.clone();
    sorted.connect_items_changed(move |_, _, _, _| u.update_header());
    let u = ui.clone();
    search.connect_search_changed(move |e| {
        u.state.borrow_mut().search = e.text().to_lowercase();
        u.filter.changed(gtk::FilterChange::Different);
    });
    let u = ui.clone();
    sidebar.connect_row_selected(move |_, row| {
        let Some(row) = row else { return };
        let section = {
            let s = u.state.borrow();
            if s.syncing_sidebar {
                return;
            }
            s.rows.get(row.index() as usize).cloned().flatten()
        };
        // A rescan rebuilds the sidebar and GTK re-emits the selection of the current section; that must not
        // close the clip that is playing.
        if let Some(section) = section.filter(|sec| *sec != u.state.borrow().section) {
            u.state.borrow_mut().section = section;
            u.filter.changed(gtk::FilterChange::Different);
            u.update_header();
            u.nav.pop_to_tag("library");
            u.split.set_show_content(true);
        }
    });
    // Double-click the video (player or editor): full screen and back.
    for v in [video.clone().upcast::<gtk::Widget>(), ui.editor.picture.clone().upcast()] {
        let dbl = gtk::GestureClick::new();
        dbl.set_propagation_phase(gtk::PropagationPhase::Capture);
        let u = Rc::downgrade(&ui);
        // On release: moving the video between press and release leaves the gesture stuck.
        dbl.connect_released(move |_, n, _, _| {
            if let (2, Some(u)) = (n, u.upgrade()) {
                u.toggle_fullscreen();
            }
        });
        v.add_controller(dbl);
    }
    // Leaving full screen another way (the window manager) restores the page.
    let u = Rc::downgrade(&ui);
    window.connect_fullscreened_notify(move |w| {
        if let (false, Some(u)) = (w.is_fullscreen(), u.upgrade()) {
            u.set_fullscreen(false);
        }
    });
    let u = ui.clone();
    nav.connect_popped(move |_, page| {
        if page == &u.editor.page {
            u.set_fullscreen(false);
        }
        if page == &u.player.page {
            u.set_fullscreen(false);
            crate::media::set_file(&u.player.video, None);
            u.state.borrow_mut().current = None;
        }
    });
    let u = ui.clone();
    window.connect_is_active_notify(move |w| {
        let stale = u.state.borrow().last_scan.is_none_or(|t| t.elapsed().as_secs() > 30);
        if w.is_active() && stale {
            u.scan();
        }
    });
    let u = ui.clone();
    window.connect_close_request(move |w| {
        u.editor.save_edit();
        let mut s = u.state.borrow_mut();
        s.store.window = Some((w.default_width(), w.default_height(), w.is_maximized()));
        s.store.save();
        drop(s);
        u.apply_recorder_now();
        // Windows: a downloaded update installs once Clips is closed (not during a recording).
        #[cfg(windows)]
        if crate::update::automatic(&u.state.borrow().store) && !crate::recorder::is_recording() {
            if let Some(setup) = crate::update::pending() {
                if let Err(e) = crate::update::install_and_exit(&setup, false) {
                    eprintln!("update: {e}");
                }
            }
        }
        glib::Propagation::Proceed
    });

    ui.install_actions(app);
    ui.load_cached();
    ui.rebuild_sidebar();
    ui.update_header();
    window.present();
    ui.scan();
    // Headless test runs (CLIPS_SHOT) must not start the recorder: it would ask to share the real screen.
    if std::env::var_os("CLIPS_SHOT").is_none() {
        let r = ui.state.borrow().store.recorder.clone();
        if r.enabled {
            // Restarts the recorder only if an update changed its command line.
            crate::recorder::apply(&r, true);
        }
    }
    ui.refresh_replay_status();
    if crate::update::automatic(&ui.state.borrow().store) {
        ui.check_updates(None);
    }
    let u = Rc::downgrade(&ui);
    glib::timeout_add_seconds_local(5, move || match u.upgrade() {
        Some(u) => {
            u.refresh_replay_status();
            glib::ControlFlow::Continue
        }
        None => glib::ControlFlow::Break,
    });
    ui.debug_hooks();
}

impl Ui {
    fn roots(&self) -> Vec<PathBuf> {
        self.state.borrow().store.folders.clone()
    }

    fn install_actions(self: &Rc<Self>, app: &adw::Application) {
        let group = gio::SimpleActionGroup::new();
        let simple = |name: &str, f: fn(&Rc<Ui>)| {
            let a = gio::SimpleAction::new(name, None);
            let u = Rc::downgrade(self);
            a.connect_activate(move |_, _| {
                if let Some(u) = u.upgrade() {
                    f(&u)
                }
            });
            group.add_action(&a);
        };
        simple("refresh", |u| u.scan());
        // `clips --save` / `--record` call app.rescan over D-Bus so a new clip shows up at once.
        let rescan = gio::SimpleAction::new("rescan", None);
        let weak = Rc::downgrade(self);
        rescan.connect_activate(move |_, _| {
            if let Some(u) = weak.upgrade() {
                u.scan();
            }
        });
        app.add_action(&rescan);
        simple("search", |u| {
            u.nav.pop_to_tag("library");
            u.search.grab_focus();
        });
        simple("folders", |u| u.show_settings(false));
        simple("recording", |u| {
            // A stopped recorder (share dialog cancelled, crash) restarts on click; otherwise open settings.
            let r = u.state.borrow().store.recorder.clone();
            if r.enabled && !crate::recorder::is_running() {
                crate::recorder::apply(&r, false);
                u.refresh_replay_status();
            } else {
                u.show_settings(true);
            }
        });
        simple("edit", |u| u.edit(false));
        simple("export", |u| u.edit(true));
        simple("add-folder", |u| u.add_folder(None));
        simple("favorite", |u| u.toggle_favorite());
        simple("copy", |u| u.copy_file());
        simple("reveal", |u| u.reveal());
        simple("open-external", |u| u.open_external());
        simple("set-game", |u| u.set_game());
        simple("hide", |u| u.toggle_hidden());
        simple("trash", |u| u.trash());
        simple("fullscreen", |u| u.toggle_fullscreen());
        simple("play-pause", |u| {
            if u.in_editor() {
                u.editor.toggle_play();
            } else if let Some(m) = u.player.video.media_stream() {
                m.set_playing(!m.is_playing());
            }
        });
        simple("seek-back", |u| u.seek_by(-5.0));
        simple("seek-forward", |u| u.seek_by(5.0));
        simple("prev", |u| u.step(-1));
        simple("next", |u| u.step(1));

        let sort = gio::SimpleAction::new_stateful("sort", Some(glib::VariantTy::STRING), &"date".to_variant());
        let order = gio::SimpleAction::new_stateful("order", Some(glib::VariantTy::STRING), &"desc".to_variant());
        let u = Rc::downgrade(self);
        let ord = order.clone();
        sort.connect_activate(move |a, p| {
            let (Some(u), Some(p)) = (u.upgrade(), p) else { return };
            a.set_state(p);
            let key = SortKey::parse(p.str().unwrap_or("date"));
            // Sensible direction for each key: newest, A→Z, longest, biggest.
            let desc = !matches!(key, SortKey::Name | SortKey::Game);
            ord.set_state(&(if desc { "desc" } else { "asc" }).to_variant());
            {
                let mut s = u.state.borrow_mut();
                s.sort = key;
                s.descending = desc;
            }
            u.sorter.changed(gtk::SorterChange::Different);
        });
        let u = Rc::downgrade(self);
        order.connect_activate(move |a, p| {
            let (Some(u), Some(p)) = (u.upgrade(), p) else { return };
            a.set_state(p);
            u.state.borrow_mut().descending = p.str() == Some("desc");
            u.sorter.changed(gtk::SorterChange::Different);
        });
        group.add_action(&sort);
        group.add_action(&order);
        self.window.insert_action_group("win", Some(&group));

        app.set_accels_for_action("win.refresh", &["<Control>r", "F5"]);
        app.set_accels_for_action("win.search", &["<Control>f"]);
        app.set_accels_for_action("win.folders", &["<Control>comma"]);
        app.set_accels_for_action("win.prev", &["<Control>Left"]);
        app.set_accels_for_action("win.next", &["<Control>Right"]);
        app.set_accels_for_action("window.close", &["<Control>w", "<Control>q"]);
    }

    fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::builder().title(text).timeout(3).build());
    }

    /// Show what the last session knew immediately; the scan fills in the rest.
    fn load_cached(&self) {
        let roots = self.roots();
        let objs: Vec<ClipObject> = {
            let mut s = self.state.borrow_mut();
            let entries: Vec<(String, Meta)> = s
                .store
                .clips
                .iter()
                .filter(|(p, m)| !m.broken && Path::new(p).exists())
                .map(|(p, m)| (p.clone(), m.clone()))
                .collect();
            entries
                .into_iter()
                .map(|(p, m)| {
                    let o = ClipObject::new(&p);
                    o.update(&m, &roots);
                    s.objects.insert(p, o.clone());
                    o
                })
                .collect()
        };
        self.list.extend_from_slice(&objs);
    }

    fn scan(self: &Rc<Self>) {
        let (folders, known) = {
            let mut s = self.state.borrow_mut();
            if s.scanning {
                s.rescan = true;
                return;
            }
            s.scanning = true;
            s.last_scan = Some(Instant::now());
            (s.store.folders.clone(), s.store.clips.clone())
        };
        let (tx, rx) = async_channel::unbounded();
        library::spawn_scan(folders, known, tx);
        let u = self.clone();
        glib::spawn_future_local(async move {
            let started = Instant::now();
            while let Ok(msg) = rx.recv().await {
                match msg {
                    Msg::Progress(n, total) => {
                        // Rescans of a known library finish instantly; only show real work.
                        if started.elapsed().as_millis() > 400 {
                            u.indexing.set_visible(true);
                            u.indexing_label.set_text(&format!("Indexing {n} of {total}"));
                        }
                    }
                    Msg::Library(found) => u.apply_library(found),
                    Msg::Thumb(path) => {
                        let target = {
                            let s = u.state.borrow();
                            s.objects.get(&path).cloned().zip(s.store.clips.get(&path).cloned())
                        };
                        if let Some((o, m)) = target {
                            o.set_thumb_file(Some(gio::File::for_path(library::thumb_path(&path, &m))));
                        }
                        u.indexing.set_visible(true);
                        u.indexing_label.set_text("Making thumbnails");
                    }
                    Msg::Done => break,
                }
            }
            u.indexing.set_visible(false);
            let again = {
                let mut s = u.state.borrow_mut();
                s.scanning = false;
                std::mem::take(&mut s.rescan)
            };
            if again {
                u.scan();
            }
        });
    }

    fn apply_library(&self, found: Vec<(String, Meta)>) {
        let roots = self.roots();
        let (updates, added, removed) = {
            let mut s = self.state.borrow_mut();
            let mut clips = HashMap::new();
            for (path, mut m) in found {
                if let Some(old) = s.store.clips.get(&path) {
                    m.favorite = old.favorite;
                    m.hidden = old.hidden;
                    m.game = old.game.clone();
                    m.edit = old.edit.clone();
                } else if let Some(g) = s.pending_games.remove(&path) {
                    m.game = Some(g);
                }
                clips.insert(path, m);
            }
            // Keep clips on a drive that is not mounted right now, so favorites survive.
            for (path, m) in &s.store.clips {
                let offline = roots.iter().any(|r| Path::new(path).starts_with(r) && !r.exists());
                if offline && !clips.contains_key(path) {
                    clips.insert(path.clone(), m.clone());
                }
            }
            s.store.clips = clips;
            s.store.save();

            let visible: HashMap<String, Meta> =
                s.store.clips.iter().filter(|(p, m)| !m.broken && Path::new(p).exists()).map(|(p, m)| (p.clone(), m.clone())).collect();
            let gone: Vec<String> = s.objects.keys().filter(|p| !visible.contains_key(*p)).cloned().collect();
            let removed: Vec<ClipObject> = gone.iter().filter_map(|p| s.objects.remove(p)).collect();
            let mut updates = Vec::new();
            let mut added = Vec::new();
            for (p, m) in visible {
                match s.objects.get(&p) {
                    Some(o) => updates.push((o.clone(), m)),
                    None => {
                        let o = ClipObject::new(&p);
                        s.objects.insert(p, o.clone());
                        added.push((o, m));
                    }
                }
            }
            (updates, added, removed)
        };
        for (o, m) in updates.iter().chain(added.iter()) {
            o.update(m, &roots);
        }
        for o in removed {
            if let Some(i) = self.list.find(&o) {
                self.list.remove(i);
            }
        }
        let added: Vec<ClipObject> = added.into_iter().map(|(o, _)| o).collect();
        self.list.extend_from_slice(&added);
        self.filter.changed(gtk::FilterChange::Different);
        self.sorter.changed(gtk::SorterChange::Different);
        self.rebuild_sidebar();
        self.update_header();
    }

    fn update_header(&self) {
        let n = self.sorted.n_items();
        let (mut secs, mut bytes) = (0.0, 0u64);
        for i in 0..n {
            if let Some(c) = self.sorted.item(i).and_downcast::<ClipObject>() {
                secs += c.duration();
                bytes += c.size();
            }
        }
        let (section, search, total) = {
            let s = self.state.borrow();
            (s.section.clone(), s.search.clone(), s.objects.len())
        };
        self.title.set_text(&section.title());
        let mins = (secs / 60.0).round() as u64;
        let time = if mins >= 60 { format!("{} h {} min", mins / 60, mins % 60) } else { format!("{mins} min") };
        let clips = if n == 1 { "1 clip".to_string() } else { format!("{n} clips") };
        self.stats.set_text(&if n == 0 { clips } else { format!("{clips} · {time} · {}", clip::format_size(bytes)) });
        let page = match (total, n) {
            (0, _) => "empty",
            (_, 0) => "none",
            _ => "grid",
        };
        if let Some(none) = self.stack.child_by_name("none").and_downcast::<adw::StatusPage>() {
            none.set_description(Some(&if search.is_empty() {
                "Nothing in this section yet.".to_string()
            } else {
                format!("Nothing matches “{search}”.")
            }));
        }
        self.stack.set_visible_child_name(page);
    }

    fn rebuild_sidebar(&self) {
        let (counts, all, recent, favs, unsorted, hidden, section) = {
            let s = self.state.borrow();
            let mut counts: BTreeMap<String, (String, usize)> = BTreeMap::new();
            let (mut all, mut recent, mut favs, mut unsorted, mut hidden) = (0, 0, 0, 0, 0);
            let cutoff = now() - RECENT_DAYS * 86400;
            for o in s.objects.values() {
                if o.hidden() {
                    hidden += 1;
                    continue;
                }
                all += 1;
                recent += (o.date() > cutoff) as usize;
                favs += o.favorite() as usize;
                let g = o.game();
                if g.is_empty() {
                    unsorted += 1;
                } else {
                    counts.entry(g.to_lowercase()).or_insert((g.clone(), 0)).1 += 1;
                }
            }
            (counts, all, recent, favs, unsorted, hidden, s.section.clone())
        };

        self.state.borrow_mut().syncing_sidebar = true;
        self.sidebar.remove_all();
        let mut rows: Vec<Option<Section>> = Vec::new();
        let mut add = |sb: &gtk::ListBox, widget: gtk::Widget, section: Option<Section>| {
            let row = gtk::ListBoxRow::builder().child(&widget).build();
            if section.is_none() {
                row.set_selectable(false);
                row.set_activatable(false);
            }
            sb.append(&row);
            rows.push(section);
        };
        for (icon, sec, n) in [
            ("view-grid-symbolic", Section::All, all),
            ("document-open-recent-symbolic", Section::Recent, recent),
            ("starred-symbolic", Section::Favorites, favs),
        ] {
            add(&self.sidebar, side_row(Some(icon), None, &sec.title(), n), Some(sec));
        }
        if !counts.is_empty() {
            add(&self.sidebar, gtk::Label::builder().label("Games").xalign(0.0).css_classes(["sidebar-heading"]).build().upcast(), None);
        }
        for (_, (name, n)) in counts {
            add(&self.sidebar, side_row(None, Some(&name), &name, n), Some(Section::Game(name)));
        }
        if unsorted > 0 || hidden > 0 {
            add(&self.sidebar, gtk::Label::builder().label("Other").xalign(0.0).css_classes(["sidebar-heading"]).build().upcast(), None);
        }
        if unsorted > 0 {
            add(&self.sidebar, side_row(Some("folder-symbolic"), None, "Unsorted", unsorted), Some(Section::Unsorted));
        }
        if hidden > 0 {
            add(&self.sidebar, side_row(Some("view-conceal-symbolic"), None, "Hidden", hidden), Some(Section::Hidden));
        }
        let idx = rows.iter().position(|r| r.as_ref() == Some(&section));
        let mut s = self.state.borrow_mut();
        s.rows = rows;
        let idx = idx.unwrap_or_else(|| {
            s.section = Section::All;
            0
        });
        drop(s);
        self.sidebar.select_row(self.sidebar.row_at_index(idx as i32).as_ref());
        self.state.borrow_mut().syncing_sidebar = false;
        if idx == 0 {
            self.filter.changed(gtk::FilterChange::Different);
        }
    }

    /// The right-click menu of a card in the library: what the clip's page offers, without opening it.
    fn clip_menu(&self, card: &gtk::Widget, c: &ClipObject, x: f64, y: f64) {
        // The actions work on the current clip.
        self.state.borrow_mut().current = Some(c.clone());
        let list = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let menu = gtk::Popover::builder().child(&list).has_arrow(false).halign(gtk::Align::Start).css_classes(["menu", "clip-menu"]).build();
        let item = |icon: &str, label: &str, action: &str| {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            row.append(&gtk::Image::from_icon_name(icon));
            row.append(&gtk::Label::new(Some(label)));
            let b = gtk::Button::builder().child(&row).css_classes(["flat"]).build();
            let (m, action) = (menu.clone(), action.to_string());
            b.connect_clicked(move |b| {
                let _ = b.activate_action(&action, None);
                m.popdown();
            });
            list.append(&b);
            b
        };
        if c.favorite() {
            item("starred-symbolic", "Remove From Favorites", "win.favorite");
        } else {
            item("non-starred-symbolic", "Add to Favorites", "win.favorite");
        }
        item("document-edit-symbolic", "Edit", "win.edit");
        item("edit-copy-symbolic", "Copy", "win.copy");
        item("folder-open-symbolic", "Show in Folder", "win.reveal");
        item("applications-games-symbolic", "Set Game…", "win.set-game");
        if c.hidden() {
            item("view-reveal-symbolic", "Show in Library", "win.hide");
        } else {
            item("view-conceal-symbolic", "Hide From Library", "win.hide");
        }
        list.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        item("user-trash-symbolic", "Delete", "win.trash").add_css_class("delete");
        menu.set_parent(card);
        menu.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        menu.connect_closed(|m| {
            // After the click that closed it is through.
            let m = m.clone();
            glib::idle_add_local_once(move || m.unparent());
        });
        menu.popup();
    }

    // ---- player

    fn open(&self, c: &ClipObject) {
        self.state.borrow_mut().current = Some(c.clone());
        crate::media::set_file(&self.player.video, Some(Path::new(&c.path())));
        self.player.page.set_title(&c.title());
        self.refresh_player();
        if self.nav.visible_page().as_ref() != Some(&self.player.page) {
            self.nav.push(&self.player.page);
        }
        self.player.video.grab_focus();
    }

    fn refresh_player(&self) {
        let Some(c) = self.current() else { return };
        self.player.title.set_text(&c.title());
        let mut parts = vec![];
        if !c.game().is_empty() && !c.subtitle().contains(&c.game()) || c.subtitle() == c.game() {
            parts.push(c.game());
        }
        if c.title() != clip::format_date(c.date()) {
            parts.push(clip::format_date(c.date()));
        }
        parts.push(clip::format_duration(c.duration()));
        parts.push(format!("{}×{}", c.width(), c.height()));
        parts.push(clip::format_size(c.size()));
        self.player.meta.set_text(&parts.iter().filter(|p| !p.is_empty()).cloned().collect::<Vec<_>>().join("  ·  "));
        self.player.meta.set_tooltip_text(Some(&c.path()));
        self.player.favorite.set_icon_name(if c.favorite() { "starred-symbolic" } else { "non-starred-symbolic" });
        self.player.favorite.set_tooltip_text(Some(if c.favorite() { "Unfavorite" } else { "Favorite" }));
    }

    fn current(&self) -> Option<ClipObject> {
        self.state.borrow().current.clone()
    }

    fn is_fullscreen_video(&self) -> bool {
        self.player.full.child().is_some()
    }

    fn in_editor(&self) -> bool {
        self.nav.visible_page().as_ref() == Some(&self.editor.page)
    }

    fn toggle_fullscreen(&self) {
        self.set_fullscreen(!self.is_fullscreen_video());
    }

    /// Show the player's or the editor's video on the whole screen, or back on its page.
    fn set_fullscreen(&self, on: bool) {
        let (p, ed) = (&self.player, &self.editor);
        if on == self.is_fullscreen_video() {
            return;
        }
        if on {
            let v: gtk::Widget = if self.nav.visible_page().as_ref() == Some(&p.page) {
                p.frame.remove(&p.video);
                p.video.clone().upcast()
            } else if self.in_editor() {
                ed.preview.remove(&ed.picture);
                ed.picture.clone().upcast()
            } else {
                return;
            };
            p.full.set_child(Some(&v));
            p.screens.set_visible_child_name("full");
            self.window.fullscreen();
            p.full.grab_focus();
        } else {
            let v = p.full.child();
            p.full.set_child(None::<&gtk::Widget>);
            p.screens.set_visible_child_name("main");
            if self.window.is_fullscreen() {
                self.window.unfullscreen();
            }
            if v.as_ref() == Some(ed.picture.upcast_ref()) {
                ed.preview.append(&ed.picture);
                ed.focus();
            } else {
                p.frame.prepend(&p.video);
                p.video.grab_focus();
            }
        }
    }

    fn seek_by(&self, secs: f64) {
        if self.in_editor() {
            return self.editor.nudge(secs);
        }
        if let Some(m) = self.player.video.media_stream().filter(|m| m.is_seekable()) {
            let from = if m.is_seeking() { self.seek_target.get() } else { m.timestamp() };
            let to = (from + (secs * 1e6) as i64).clamp(0, m.duration().max(0));
            self.seek_target.set(to);
            m.seek(to);
        }
    }

    fn step(&self, delta: i32) {
        if self.nav.visible_page().as_ref() != Some(&self.player.page) {
            return;
        }
        let Some(c) = self.current() else { return };
        let n = self.sorted.n_items();
        let Some(i) = (0..n).find(|&i| self.sorted.item(i).as_ref() == Some(c.upcast_ref())) else { return };
        let j = i as i64 + delta as i64;
        if (0..n as i64).contains(&j) {
            if let Some(next) = self.sorted.item(j as u32).and_downcast::<ClipObject>() {
                self.open(&next);
            }
        }
    }

    /// Change the stored metadata of the current clip and refresh everything that shows it.
    fn edit_current(&self, f: impl FnOnce(&mut Meta)) -> Option<ClipObject> {
        let c = self.current()?;
        let roots = self.roots();
        let meta = {
            let mut s = self.state.borrow_mut();
            let m = s.store.clips.get_mut(&c.path())?;
            f(m);
            let m = m.clone();
            s.store.save();
            m
        };
        c.update(&meta, &roots);
        self.filter.changed(gtk::FilterChange::Different);
        self.sorter.changed(gtk::SorterChange::Different);
        self.rebuild_sidebar();
        self.update_header();
        self.refresh_player();
        Some(c)
    }

    fn toggle_favorite(&self) {
        self.edit_current(|m| m.favorite = !m.favorite);
    }

    fn toggle_hidden(&self) {
        if let Some(c) = self.edit_current(|m| m.hidden = !m.hidden) {
            self.toast(if c.hidden() { "Hidden from the library" } else { "Back in the library" });
            if c.hidden() {
                self.nav.pop_to_tag("library");
            }
        }
    }

    fn set_game(self: &Rc<Self>) {
        let Some(c) = self.current() else { return };
        let entry = gtk::Entry::builder().text(c.game()).placeholder_text("Game name").activates_default(true).build();
        let dialog = adw::AlertDialog::new(Some("Set Game"), Some("Leave empty to detect it from the file name again."));
        dialog.set_extra_child(Some(&entry));
        dialog.add_responses(&[("cancel", "Cancel"), ("save", "Save")]);
        dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("save"));
        dialog.set_close_response("cancel");
        let u = self.clone();
        dialog.connect_response(Some("save"), move |_, _| {
            let name = entry.text().trim().to_string();
            u.edit_current(|m| m.game = (!name.is_empty()).then_some(name));
        });
        dialog.present(Some(&self.window));
    }

    fn copy_file(&self) {
        let Some(c) = self.current() else { return };
        crate::platform::copy_file(&self.window, Path::new(&c.path()));
        self.toast("Copied — paste it into a chat or folder");
    }

    fn reveal(&self) {
        let Some(c) = self.current() else { return };
        gtk::FileLauncher::new(Some(&gio::File::for_path(c.path()))).open_containing_folder(Some(&self.window), gio::Cancellable::NONE, |_| {});
    }

    fn open_external(&self) {
        let Some(c) = self.current() else { return };
        self.player.video.media_stream().inspect(|m| m.pause());
        gtk::FileLauncher::new(Some(&gio::File::for_path(c.path()))).launch(Some(&self.window), gio::Cancellable::NONE, |_| {});
    }

    fn trash(self: &Rc<Self>) {
        let Some(c) = self.current() else { return };
        let name = Path::new(&c.path()).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let bin = if cfg!(windows) { "Recycle Bin" } else { "Trash" };
        let dialog = adw::AlertDialog::new(Some(&format!("Move to {bin}?")), Some(&format!("“{name}” will be moved to the {bin}. You can restore it from there.")));
        dialog.add_responses(&[("cancel", "Cancel"), ("trash", &format!("Move to {bin}"))]);
        dialog.set_response_appearance("trash", adw::ResponseAppearance::Destructive);
        dialog.set_close_response("cancel");
        let u = self.clone();
        dialog.connect_response(Some("trash"), move |_, _| {
            crate::media::set_file(&u.player.video, None);
            match gio::File::for_path(c.path()).trash(gio::Cancellable::NONE) {
                Ok(()) => {
                    {
                        let mut s = u.state.borrow_mut();
                        s.store.clips.remove(&c.path());
                        s.objects.remove(&c.path());
                        s.store.save();
                    }
                    if let Some(i) = u.list.find(&c) {
                        u.list.remove(i);
                    }
                    u.nav.pop_to_tag("library");
                    u.rebuild_sidebar();
                    u.update_header();
                    u.toast(if cfg!(windows) { "Moved to Recycle Bin" } else { "Moved to Trash" });
                }
                Err(e) => u.toast(&format!("Could not move to the {bin}: {}", e.message())),
            }
        });
        dialog.present(Some(&self.window));
    }

    // ---- folders

    fn show_settings(self: &Rc<Self>, recording: bool) {
        let dialog = adw::PreferencesDialog::new();
        dialog.set_title("Settings");
        let rec_page = self.recording_page();
        dialog.add(&rec_page);
        let page = adw::PreferencesPage::builder().title("Library").icon_name("folder-videos-symbolic").build();
        let group = adw::PreferencesGroup::builder()
            .title("Folders")
            .description("Clips in these folders and all their subfolders show up in the library. Files are never moved or changed.")
            .build();
        let add = gtk::Button::builder().icon_name("list-add-symbolic").tooltip_text("Add Folder").css_classes(["flat"]).build();
        group.set_header_suffix(Some(&add));
        page.add(&group);
        dialog.add(&page);
        let rows: Rc<RefCell<Vec<adw::ActionRow>>> = Rc::default();
        let fill = {
            let (u, group, rows) = (Rc::downgrade(self), group.clone(), rows.clone());
            Rc::new(move || {
                let Some(u) = u.upgrade() else { return };
                for r in rows.borrow_mut().drain(..) {
                    group.remove(&r);
                }
                for folder in u.roots() {
                    let row = adw::ActionRow::builder()
                        .title(folder.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())
                        .subtitle(folder.to_string_lossy())
                        .build();
                    row.add_prefix(&gtk::Image::from_icon_name("folder-symbolic"));
                    let remove = gtk::Button::builder().icon_name("user-trash-symbolic").tooltip_text("Remove From Library").valign(gtk::Align::Center).css_classes(["flat"]).build();
                    let u2 = Rc::downgrade(&u);
                    remove.connect_clicked(move |_| {
                        let Some(u) = u2.upgrade() else { return };
                        u.state.borrow_mut().store.folders.retain(|f| f != &folder);
                        u.state.borrow().store.save();
                        u.scan();
                        let refresh = u.folders_refresh.borrow().clone();
                        if let Some(f) = refresh {
                            f();
                        }
                    });
                    row.add_suffix(&remove);
                    group.add(&row);
                    rows.borrow_mut().push(row);
                }
            })
        };
        fill();
        *self.folders_refresh.borrow_mut() = Some(fill.clone());
        let u = self.clone();
        add.connect_clicked(move |_| u.add_folder(Some(fill.clone())));

        let updates = adw::PreferencesGroup::builder().title("Updates").build();
        let auto = adw::SwitchRow::builder()
            .title("Update Automatically")
            .subtitle("Look for a new version when Clips opens and install it")
            .active(!self.state.borrow().store.manual_updates)
            .build();
        let u = self.clone();
        auto.connect_active_notify(move |row| {
            let mut s = u.state.borrow_mut();
            s.store.manual_updates = !row.is_active();
            s.store.save();
        });
        let version = adw::ActionRow::builder().title("Version").subtitle(format!("Clips {}", env!("CARGO_PKG_VERSION"))).build();
        let check = gtk::Button::builder().label("Check Now").valign(gtk::Align::Center).build();
        let (u, row) = (self.clone(), version.clone());
        check.connect_clicked(move |b| {
            b.set_sensitive(false);
            row.set_subtitle("Checking…");
            let (row, b) = (row.clone(), b.clone());
            u.check_updates(Some(Rc::new(move |text: &str| {
                row.set_subtitle(text);
                b.set_sensitive(true);
            })));
        });
        version.add_suffix(&check);
        updates.add(&auto);
        updates.add(&version);
        page.add(&updates);

        let u = self.clone();
        dialog.connect_closed(move |_| *u.folders_refresh.borrow_mut() = None);
        dialog.set_visible_page(if recording { rec_page.upcast_ref::<adw::PreferencesPage>() } else { &page });
        dialog.present(Some(&self.window));
    }

    fn add_folder(self: &Rc<Self>, after: Option<Rc<dyn Fn()>>) {
        let u = self.clone();
        gtk::FileDialog::builder().title("Add Clip Folder").modal(true).build().select_folder(
            Some(&self.window),
            gio::Cancellable::NONE,
            move |res| {
                let Some(path) = res.ok().and_then(|f| f.path()) else { return };
                {
                    let mut s = u.state.borrow_mut();
                    if s.store.folders.contains(&path) {
                        return;
                    }
                    s.store.folders.push(path);
                    s.store.save();
                }
                u.scan();
                if let Some(f) = after {
                    f();
                }
            },
        );
    }

    // ---- recording

    fn refresh_replay_status(&self) {
        let r = self.state.borrow().store.recorder.clone();
        let running = r.enabled && crate::recorder::is_running();
        let key = gtk::accelerator_parse(&r.save_key).map(|(k, m)| gtk::accelerator_get_label(k, m).to_string()).unwrap_or_default();
        let text = match (r.enabled, running) {
            (false, _) => "Instant Replay off".to_string(),
            (true, true) => format!("Instant Replay · {key}"),
            (true, false) => "Instant Replay stopped · Start".to_string(),
        };
        self.replay_label.set_text(&text);
        if running {
            self.replay_icon.add_css_class("replay-on");
        } else {
            self.replay_icon.remove_css_class("replay-on");
        }
    }

    /// Change the recorder settings, save them and restart the recorder to match.
    fn update_recorder(self: &Rc<Self>, f: impl FnOnce(&mut crate::recorder::Recorder)) {
        let r = {
            let mut s = self.state.borrow_mut();
            f(&mut s.store.recorder);
            // Clips must land in a library folder so they show up here.
            let dir = s.store.recorder.dir.clone();
            if !s.store.folders.iter().any(|f| dir.starts_with(f)) {
                s.store.folders.push(dir);
            }
            s.store.save();
            s.store.recorder.clone()
        };
        // Saved at once; the recorder restarts when the value has settled (typing "120" is one restart).
        let instant = r.enabled != crate::recorder::is_running();
        if let Some(id) = self.recorder_apply.take() {
            id.remove();
        }
        let u = Rc::downgrade(self);
        let id = glib::timeout_add_local_once(std::time::Duration::from_millis(if instant { 0 } else { 800 }), move || {
            if let Some(u) = u.upgrade() {
                u.recorder_apply.take();
                u.apply_recorder();
            }
        });
        *self.recorder_apply.borrow_mut() = Some(id);
    }

    /// Restart the recorder with the saved settings.
    fn apply_recorder(self: &Rc<Self>) {
        let r = self.state.borrow().store.recorder.clone();
        crate::recorder::apply(&r, true);
        self.refresh_replay_status();
        let u = Rc::downgrade(self);
        glib::timeout_add_seconds_local_once(3, move || {
            if let Some(u) = u.upgrade() {
                u.refresh_replay_status();
            }
        });
    }

    /// A settings change still waiting to reach the recorder goes now (Clips is closing).
    fn apply_recorder_now(self: &Rc<Self>) {
        if let Some(id) = self.recorder_apply.take() {
            id.remove();
            let r = self.state.borrow().store.recorder.clone();
            crate::recorder::apply(&r, true);
        }
    }

    /// Look for a newer Clips and get it ready (see `update`). Settings' "Check Now" passes `report`,
    /// which gets the outcome as a line; the check at start only speaks up when there is something new.
    fn check_updates(self: &Rc<Self>, report: Option<Rc<dyn Fn(&str)>>) {
        use crate::update::Prepared;
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let r = crate::update::check().and_then(|r| r.map(|r| crate::update::prepare(&r)).transpose());
            let _ = tx.send_blocking(r);
        });
        let u = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Ok(r) = rx.recv().await else { return };
            let Some(u) = u.upgrade() else { return };
            let (text, button) = match &r {
                Ok(None) => (format!("Clips {} is the latest version", env!("CARGO_PKG_VERSION")), None),
                Ok(Some(Prepared::Installed(v))) => (format!("Clips {v} is installed"), Some("Restart")),
                Ok(Some(Prepared::Ready(v))) => (format!("Clips {v} is ready to install"), Some("Restart")),
                Ok(Some(Prepared::Manual(v))) => (format!("Clips {v} is out"), Some("Download")),
                Err(e) => (format!("Couldn't update: {e}"), None),
            };
            eprintln!("update: {text}");
            if let Some(f) = &report {
                f(&text);
            }
            let Some(button) = button else { return };
            let toast = adw::Toast::builder().title(&text).button_label(button).timeout(10).build();
            let u2 = Rc::downgrade(&u);
            toast.connect_button_clicked(move |_| {
                let Some(u) = u2.upgrade() else { return };
                match &r {
                    Ok(Some(Prepared::Manual(_))) => {
                        gtk::UriLauncher::new(crate::update::RELEASES).launch(Some(&u.window), gio::Cancellable::NONE, |_| {});
                        return;
                    }
                    #[cfg(windows)]
                    Ok(Some(Prepared::Ready(_))) => match crate::update::pending().map(|p| crate::update::install_and_exit(&p, true)) {
                        Some(Ok(())) => {}
                        Some(Err(e)) => return u.toast(&format!("Couldn't update: {e}")),
                        None => return,
                    },
                    _ => crate::update::relaunch(),
                }
                u.apply_recorder_now();
                u.window.close();
                if let Some(app) = u.window.application() {
                    app.quit();
                }
            });
            u.toasts.add_toast(toast);
        });
    }

    fn recording_page(self: &Rc<Self>) -> adw::PreferencesPage {
        let r = self.state.borrow().store.recorder.clone();
        let page = adw::PreferencesPage::builder().title("Recording").icon_name("media-record-symbolic").build();

        let replay = adw::PreferencesGroup::builder()
            .title("Instant Replay")
            .description(if cfg!(windows) {
                "Clips keeps the last moments of your main screen and sound in memory. Press the shortcut to save them as a clip, filed under the game you're playing. Clips sits in the notification area while it records and starts when you sign in."
            } else {
                "Clips keeps the last moments of your screen and sound in memory. Press the shortcut to save them as a clip, filed under the game you're playing. The first time, GNOME asks which screen to share: pick your monitor."
            })
            .build();
        let on = adw::SwitchRow::builder().title("Instant Replay").active(r.enabled).build();
        let u = self.clone();
        on.connect_active_notify(move |row| {
            let v = row.is_active();
            u.update_recorder(|r| r.enabled = v);
        });
        replay.add(&on);

        use crate::export::spin_row;
        let len = spin_row("Clip Length (seconds)", r.seconds as f64, (5.0, 3600.0), 5.0, 0, &[(30.0, "30 s"), (60.0, "1 min"), (120.0, "2 min"), (300.0, "5 min")]);
        let fps = spin_row("Frame Rate", r.fps as f64, (10.0, 240.0), 1.0, 0, &[(30.0, "30"), (60.0, "60"), (120.0, "120"), (144.0, "144")]);
        const QUALITY: [(&str, &str); 5] = [("medium", "Medium"), ("high", "High"), ("very_high", "Very High"), ("ultra", "Ultra"), ("custom", "Custom")];
        let quality = adw::ComboRow::builder()
            .title("Quality")
            .model(&gtk::StringList::new(&QUALITY.map(|q| q.1)))
            .selected(QUALITY.iter().position(|q| q.0 == r.quality).unwrap_or(2) as u32)
            .build();
        let bitrate = spin_row("Video Bitrate (Mbit/s)", r.bitrate as f64 / 1000.0, (1.0, 150.0), 1.0, 0, &[(10.0, "10"), (25.0, "25"), (50.0, "50")]);
        bitrate.set_subtitle("Higher is sharper in fast motion, and takes more memory");
        // What the choice costs: the buffer is kept in memory.
        let show = {
            let (len, quality, bitrate) = (len.clone(), quality.clone(), bitrate.clone());
            move |r: &crate::recorder::Recorder| {
                len.set_subtitle(&format!("Keeps about {} in memory", crate::clip::format_size((crate::recorder::buffer_mb(r) * 1e6) as u64)));
                quality.set_subtitle(&format!("{} Mbit/s", r.kbps() / 1000));
                bitrate.set_visible(r.quality == "custom");
            }
        };
        show(&r);
        let show = Rc::new(show);
        let (u, sh) = (self.clone(), show.clone());
        len.connect_value_notify(move |row| {
            let v = row.value().round() as u32;
            u.update_recorder(|r| r.seconds = v);
            sh(&u.state.borrow().store.recorder);
        });
        let u = self.clone();
        fps.connect_value_notify(move |row| {
            let v = row.value().round() as u32;
            u.update_recorder(|r| r.fps = v);
        });
        let (u, sh) = (self.clone(), show.clone());
        quality.connect_selected_notify(move |row| {
            let v = QUALITY[row.selected() as usize % QUALITY.len()].0.to_string();
            u.update_recorder(|r| r.quality = v);
            sh(&u.state.borrow().store.recorder);
        });
        let (u, sh) = (self.clone(), show.clone());
        bitrate.connect_value_notify(move |row| {
            let v = (row.value() * 1000.0).round() as u32;
            u.update_recorder(|r| r.bitrate = v);
            sh(&u.state.borrow().store.recorder);
        });
        for w in [len.upcast_ref::<gtk::Widget>(), fps.upcast_ref(), quality.upcast_ref(), bitrate.upcast_ref()] {
            replay.add(w);
            on.bind_property("active", w, "sensitive").sync_create().build();
        }
        page.add(&replay);

        // Every source gets its own audio track, so the editor can mute it or turn it down.
        let audio = adw::PreferencesGroup::builder()
            .title("Audio Tracks")
            .description("Game and desktop sound is always recorded. Each source below gets its own track, so you can mute it or change its volume when you edit a clip.")
            .build();
        let mic = adw::SwitchRow::builder().title("Microphone").subtitle("Your default microphone, on its own track").active(r.mic).build();
        let u = self.clone();
        mic.connect_active_notify(move |row| {
            let v = row.is_active();
            u.update_recorder(|r| r.mic = v);
        });
        audio.add(&mic);
        let apps_row = adw::ActionRow::builder().title("Apps on Their Own Track").build();
        let describe = |apart: &[String]| {
            if apart.is_empty() {
                "None. For example, put Discord voice chat on its own track".to_string()
            } else {
                apart.iter().map(|a| crate::recorder::app_label(a)).collect::<Vec<_>>().join(", ")
            }
        };
        apps_row.set_subtitle(&describe(&r.apart));
        let choose = gtk::Button::builder().label("Choose…").valign(gtk::Align::Center).build();
        let (u, row) = (self.clone(), apps_row.clone());
        choose.connect_clicked(move |_| {
            let (u2, row) = (u.clone(), row.clone());
            u.choose_apps(move |apart| {
                row.set_subtitle(&describe(&apart));
                u2.update_recorder(|r| r.apart = apart);
            });
        });
        apps_row.add_suffix(&choose);
        audio.add(&apps_row);
        for w in [mic.upcast_ref::<gtk::Widget>(), apps_row.upcast_ref()] {
            on.bind_property("active", w, "sensitive").sync_create().build();
        }
        page.add(&audio);

        let keys = adw::PreferencesGroup::builder().title("Shortcuts").description("They work everywhere, also in full-screen games.").build();
        for (title, record) in [("Save Clip", false), ("Start / Stop Recording", true)] {
            let accel = if record { r.record_key.clone() } else { r.save_key.clone() };
            let label = gtk::ShortcutLabel::builder().accelerator(accel.as_str()).valign(gtk::Align::Center).build();
            let row = adw::ActionRow::builder().title(title).activatable(true).build();
            row.add_suffix(&label);
            row.add_suffix(&gtk::Image::from_icon_name("document-edit-symbolic"));
            let u = self.clone();
            let title = title.to_string();
            row.connect_activated(move |_| {
                let (u2, label) = (u.clone(), label.clone());
                u.capture_shortcut(&title, move |accel| {
                    // A plain letter or number also fires while typing anywhere; say so, but allow it.
                    if gtk::accelerator_parse(&accel).is_some_and(|(k, m)| m.is_empty() && k.to_unicode().is_some_and(|c| c.is_alphanumeric() || c == ' ')) {
                        u2.toast("Heads-up: this key alone also fires while you type in other apps");
                    }
                    label.set_accelerator(&accel);
                    u2.update_recorder(|r| if record { r.record_key = accel } else { r.save_key = accel });
                });
            });
            on.bind_property("active", &row, "sensitive").sync_create().build();
            keys.add(&row);
        }
        page.add(&keys);

        let place = adw::PreferencesGroup::builder().title("Saved To").build();
        let dir_row = adw::ActionRow::builder().title("Clips Folder").subtitle(r.dir.to_string_lossy()).build();
        let open = gtk::Button::builder().icon_name("folder-open-symbolic").tooltip_text("Open Folder").valign(gtk::Align::Center).css_classes(["flat"]).build();
        let dir = r.dir.clone();
        let w = self.window.clone();
        open.connect_clicked(move |_| {
            let _ = std::fs::create_dir_all(&dir);
            gtk::FileLauncher::new(Some(&gio::File::for_path(&dir))).launch(Some(&w), gio::Cancellable::NONE, |_| {});
        });
        let change = gtk::Button::builder().label("Change…").valign(gtk::Align::Center).build();
        let u = self.clone();
        let row = dir_row.clone();
        change.connect_clicked(move |_| {
            let (u2, row) = (u.clone(), row.clone());
            gtk::FileDialog::builder().title("Save Clips To").modal(true).build().select_folder(Some(&u.window), gio::Cancellable::NONE, move |res| {
                if let Some(path) = res.ok().and_then(|f| f.path()) {
                    row.set_subtitle(&path.to_string_lossy());
                    u2.update_recorder(|r| r.dir = path);
                    u2.scan();
                }
            });
        });
        dir_row.add_suffix(&open);
        dir_row.add_suffix(&change);
        place.add(&dir_row);
        page.add(&place);
        page
    }

    /// Pick which apps get their own audio track, from the apps playing sound now plus the current choice.
    fn choose_apps(self: &Rc<Self>, done: impl Fn(Vec<String>) + 'static) {
        // Listing apps can take a moment (Linux starts GPU Screen Recorder once); keep the window responsive meanwhile.
        let (tx, rx) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let _ = tx.send_blocking(crate::recorder::audio_apps());
        });
        let u = self.clone();
        glib::spawn_future_local(async move {
            if let Ok(apps) = rx.recv().await {
                u.show_apps(apps, done);
            }
        });
    }

    fn show_apps(&self, mut apps: Vec<String>, done: impl Fn(Vec<String>) + 'static) {
        let current = self.state.borrow().store.recorder.apart.clone();
        for a in &current {
            if !apps.contains(a) {
                apps.push(a.clone());
            }
        }
        let dialog = adw::AlertDialog::new(
            Some("Apps on Their Own Track"),
            Some(if cfg!(windows) {
                "Apps that have sound open are listed. Start the app (join a voice call for Discord), then open this again."
            } else {
                "Only apps that are playing sound right now are listed. Start the app (join a voice call for Discord), then open this again."
            }),
        );
        let list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
        let mut checks = vec![];
        for a in &apps {
            let check = gtk::CheckButton::builder().active(current.contains(a)).valign(gtk::Align::Center).build();
            let row = adw::ActionRow::builder().title(crate::recorder::app_label(a)).subtitle(a.as_str()).activatable_widget(&check).build();
            row.add_prefix(&check);
            list.append(&row);
            checks.push((a.clone(), check));
        }
        if apps.is_empty() {
            list.append(&adw::ActionRow::builder().title("No apps are playing sound").build());
        }
        dialog.set_extra_child(Some(&list));
        dialog.add_responses(&[("cancel", "Cancel"), ("save", "Save")]);
        dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
        dialog.set_close_response("cancel");
        dialog.connect_response(Some("save"), move |_, _| {
            done(checks.iter().filter(|(_, c)| c.is_active()).map(|(a, _)| a.clone()).collect());
        });
        dialog.present(Some(&self.window));
    }

    /// Ask for a key combination; `done` gets it as a GTK accelerator string ("<Alt>F9").
    fn capture_shortcut(&self, title: &str, done: impl Fn(String) + 'static) {
        let dialog = adw::AlertDialog::new(
            Some(title),
            Some("Press a single key (like F9), or hold Ctrl, Alt, Shift or Super and press a key (like Alt+F9).\nEsc cancels."),
        );
        dialog.add_response("cancel", "Cancel");
        dialog.set_close_response("cancel");
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let d = dialog.clone();
        keys.connect_key_pressed(move |ctl, key, code, state| {
            let mods = state & gtk::accelerator_get_default_mod_mask();
            if key == gdk::Key::Escape && mods.is_empty() {
                d.close();
                return glib::Propagation::Stop;
            }
            let modifier_only = key.name().is_some_and(|n| ["Shift", "Control", "Alt", "Super", "Meta", "ISO_Level3"].iter().any(|m| n.starts_with(m)));
            if modifier_only {
                return glib::Propagation::Proceed;
            }
            // With Alt or AltGr held, some layouts turn a key into another character (Alt+D is "ð" on
            // US International). A global shortcut is about the key, so use the key's plain character:
            // the active layout's first, then other layouts' (a Cyrillic layout has no Latin letters).
            let mut plain: Vec<_> = ctl
                .widget()
                .and_then(|w| w.display().map_keycode(code))
                .unwrap_or_default()
                .into_iter()
                .filter(|(k, _)| k.level() == 0)
                .collect();
            plain.sort_by_key(|(k, _)| (k.group() as u32 != ctl.group(), k.group()));
            let accel = plain
                .into_iter()
                .map(|(_, v)| v)
                .chain([key])
                .map(|k| gtk::accelerator_name(k.to_lower(), mods).to_string())
                .find(|a| crate::recorder::shortcut_ok(a));
            match accel {
                Some(a) => {
                    done(a);
                    d.close();
                }
                None => {
                    d.set_body("That key can't be used as a global shortcut. Try a function key (like F9), or Alt plus a letter or number.\nEsc cancels.");
                }
            }
            glib::Propagation::Stop
        });
        dialog.add_controller(keys);
        dialog.present(Some(&self.window));
    }

    // ---- editor

    /// Open the clip in the editor; `export` goes straight to the export dialog.
    fn edit(self: &Rc<Self>, export: bool) {
        let Some(c) = self.current() else { return };
        if let Some(m) = self.player.video.media_stream() {
            m.pause();
        }
        // "osu! 3 Dec 2026 18.53" reads better than "Clip_2026-12-03_18-53-12" as an export name.
        let title = c.title().trim_end_matches(" (Trimmed)").to_string();
        let game = c.game();
        let name = if game.is_empty() || title.contains(&game) { title } else { format!("{game} {title}") };
        let name = name.replace(':', ".").replace([',', '/', '\\'], "").replace("  ", " ");
        let edit = self.state.borrow().store.clips.get(&c.path()).and_then(|m| m.edit.clone());
        self.editor.open(Path::new(&c.path()), &name, &game, edit.as_ref());
        self.state.borrow_mut().edit_game = game;
        self.nav.push(&self.editor.page);
        if export {
            self.editor.export();
        }
    }

    /// Test hooks for headless screenshots: CLIPS_SECTION=<game>, CLIPS_OPEN=<index>, CLIPS_RESCAN=1, CLIPS_EDIT=1, CLIPS_EXPORT=1, CLIPS_SETTINGS=1 (or library),
    /// CLIPS_SHOT=<png path> (taken after CLIPS_DELAY seconds, default 6; the app then quits).
    fn debug_hooks(self: &Rc<Self>) {
        let Ok(shot) = std::env::var("CLIPS_SHOT") else { return };
        let delay = std::env::var("CLIPS_DELAY").ok().and_then(|d| d.parse().ok()).unwrap_or(6);
        let u = self.clone();
        glib::timeout_add_seconds_local_once(delay, move || {
            if let Ok(g) = std::env::var("CLIPS_SECTION") {
                let idx = u.state.borrow().rows.iter().position(|r| matches!(r, Some(Section::Game(n)) if *n == g) || (g == "Favorites" && *r == Some(Section::Favorites)) || (g == "Recent" && *r == Some(Section::Recent)));
                if let Some(i) = idx {
                    u.sidebar.select_row(u.sidebar.row_at_index(i as i32).as_ref());
                }
            }
            if let Some(i) = std::env::var("CLIPS_OPEN").ok().and_then(|i| i.parse().ok()) {
                if let Some(c) = u.sorted.item(i).and_downcast::<ClipObject>() {
                    u.open(&c);
                }
            }
            if std::env::var_os("CLIPS_RESCAN").is_some() {
                u.scan();
            }
            if std::env::var_os("CLIPS_EDIT").is_some() {
                u.edit(false);
            }
            if let Some(file) = std::env::var_os("CLIPS_EDIT_FILE") {
                let path = PathBuf::from(file);
                let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                u.editor.open(&path, &stem, &std::env::var("CLIPS_EDIT_GAME").unwrap_or_default(), None);
                u.nav.push(&u.editor.page);
                if std::env::var_os("CLIPS_EXPORT").is_some() {
                    u.editor.export();
                }
            }
            if let Some(other) = std::env::var_os("CLIPS_EDITOR_DEMO") {
                u.edit(false);
                let ed = u.editor.clone();
                glib::timeout_add_seconds_local_once(1, move || ed.demo(PathBuf::from(other)));
            }
            if std::env::var_os("CLIPS_EXPORT").is_some() && std::env::var_os("CLIPS_EDIT_FILE").is_none() {
                u.edit(true);
            }
            if let Some(page) = std::env::var_os("CLIPS_SETTINGS") {
                u.show_settings(page != "library");
            }
            let u2 = u.clone();
            glib::timeout_add_seconds_local_once(std::env::var("CLIPS_SHOT_AFTER").ok().and_then(|v| v.parse().ok()).unwrap_or(3), move || {
                if let Some(m) = u2.player.video.media_stream() {
                    eprintln!("player: prepared={} playing={} at {:.2}s of {:.2}s error={:?}", m.is_prepared(), m.is_playing(), m.timestamp() as f64 / 1e6, m.duration() as f64 / 1e6, m.error().map(|e| e.to_string()));
                }
                // The window's content on its background (a WidgetPaintable of the window comes out empty while a
                // video plays).
                let w = &u2.window;
                let snap = gtk::Snapshot::new();
                snap.append_color(&gdk::RGBA::new(0.13, 0.13, 0.15, 1.0), &gtk::graphene::Rect::new(0.0, 0.0, w.width() as f32, w.height() as f32));
                if let Some(child) = w.child() {
                    w.snapshot_child(&child, &snap);
                }
                if let (Some(node), Some(renderer)) = (snap.to_node(), w.renderer()) {
                    if let Err(e) = renderer.render_texture(&node, None).save_to_png(&shot) {
                        eprintln!("screenshot: {e}");
                    }
                }
                w.destroy();
            });
        });
    }
}

fn side_row(icon: Option<&str>, avatar: Option<&str>, label: &str, count: usize) -> gtk::Widget {
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    if let Some(icon) = icon {
        b.append(&gtk::Image::from_icon_name(icon));
    }
    if let Some(name) = avatar {
        let av = adw::Avatar::new(22, Some(name), true);
        let art = library::art_dir().join(format!("{name}.png"));
        if let Ok(tex) = gdk::Texture::from_filename(&art) {
            av.set_custom_image(Some(&tex));
        }
        b.append(&av);
    }
    b.append(&gtk::Label::builder().label(label).xalign(0.0).hexpand(true).ellipsize(pango::EllipsizeMode::End).build());
    b.append(&gtk::Label::builder().label(count.to_string()).css_classes(["count"]).build());
    b.upcast()
}

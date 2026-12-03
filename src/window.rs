//! The main window: sidebar (library sections and games), clip grid, and player page.

use crate::clip::{self, ClipObject};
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
}

struct Player {
    page: adw::NavigationPage,
    video: gtk::Video,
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
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, item| {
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
    let p_title = gtk::Label::builder().xalign(0.0).css_classes(["player-title"]).ellipsize(pango::EllipsizeMode::End).build();
    let p_meta = gtk::Label::builder().xalign(0.0).css_classes(["player-meta"]).ellipsize(pango::EllipsizeMode::End).build();
    let info = gtk::Box::new(gtk::Orientation::Vertical, 3);
    info.add_css_class("player-info");
    info.append(&p_title);
    info.append(&p_meta);
    let p_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
    p_box.append(&video);
    p_box.append(&info);
    let btn = |icon: &str, tip: &str, action: &str| gtk::Button::builder().icon_name(icon).tooltip_text(tip).action_name(action).build();
    let p_menu = gio::Menu::new();
    p_menu.append(Some("Set Game…"), Some("win.set-game"));
    p_menu.append(Some("Open With Default Player"), Some("win.open-external"));
    p_menu.append(Some("Hide / Unhide"), Some("win.hide"));
    p_menu.append(Some("Move to Trash…"), Some("win.trash"));
    let p_header = adw::HeaderBar::new();
    p_header.pack_start(&btn("media-skip-backward-symbolic", "Previous Clip (Ctrl+←)", "win.prev"));
    p_header.pack_start(&btn("media-skip-forward-symbolic", "Next Clip (Ctrl+→)", "win.next"));
    p_header.pack_end(&gtk::MenuButton::builder().icon_name("view-more-symbolic").menu_model(&p_menu).build());
    p_header.pack_end(&btn("folder-open-symbolic", "Show in Files", "win.reveal"));
    p_header.pack_end(&btn("edit-copy-symbolic", "Copy File", "win.copy"));
    let favorite = btn("non-starred-symbolic", "Favorite", "win.favorite");
    p_header.pack_end(&favorite);
    let p_view = adw::ToolbarView::new();
    p_view.add_top_bar(&p_header);
    p_view.set_content(Some(&p_box));
    let p_page = adw::NavigationPage::builder().child(&p_view).title("Clip").tag("player").build();
    let keys = gtk::ShortcutController::new();
    for (trigger, action) in [("Escape", "navigation.pop"), ("Delete", "win.trash"), ("Page_Up", "win.prev"), ("Page_Down", "win.next")] {
        keys.add_shortcut(gtk::Shortcut::new(gtk::ShortcutTrigger::parse_string(trigger), Some(gtk::NamedAction::new(action))));
    }
    p_page.add_controller(keys);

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
    let side_page = adw::NavigationPage::builder().child(&side_view).title("Clips").build();

    let split = adw::NavigationSplitView::new();
    split.set_sidebar(Some(&side_page));
    split.set_content(Some(&adw::NavigationPage::builder().child(&nav).title("Library").build()));
    split.set_min_sidebar_width(230.0);
    split.set_max_sidebar_width(290.0);

    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&split));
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
        player: Player { page: p_page, video, title: p_title, meta: p_meta, favorite },
        folders_refresh: RefCell::new(None),
    });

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
        if let Some(section) = section {
            u.state.borrow_mut().section = section;
            u.filter.changed(gtk::FilterChange::Different);
            u.update_header();
            u.nav.pop_to_tag("library");
            u.split.set_show_content(true);
        }
    });
    let u = ui.clone();
    nav.connect_popped(move |_, page| {
        if page == &u.player.page {
            u.player.video.set_file(None::<&gio::File>);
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
        let mut s = u.state.borrow_mut();
        s.store.window = Some((w.default_width(), w.default_height(), w.is_maximized()));
        s.store.save();
        glib::Propagation::Proceed
    });

    ui.install_actions(app);
    ui.load_cached();
    ui.rebuild_sidebar();
    ui.update_header();
    window.present();
    ui.scan();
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
        simple("search", |u| {
            u.nav.pop_to_tag("library");
            u.search.grab_focus();
        });
        simple("folders", |u| u.show_folders());
        simple("add-folder", |u| u.add_folder(None));
        simple("favorite", |u| u.toggle_favorite());
        simple("copy", |u| u.copy_file());
        simple("reveal", |u| u.reveal());
        simple("open-external", |u| u.open_external());
        simple("set-game", |u| u.set_game());
        simple("hide", |u| u.toggle_hidden());
        simple("trash", |u| u.trash());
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

    // ---- player

    fn open(&self, c: &ClipObject) {
        self.state.borrow_mut().current = Some(c.clone());
        self.player.video.set_file(Some(&gio::File::for_path(c.path())));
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

    fn step(&self, delta: i32) {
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
        let files = gdk::FileList::from_array(&[gio::File::for_path(c.path())]);
        self.window.clipboard().set_content(Some(&gdk::ContentProvider::for_value(&files.to_value()))).ok();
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
        let dialog = adw::AlertDialog::new(Some("Move to Trash?"), Some(&format!("“{name}” will be moved to the Trash. You can restore it from there.")));
        dialog.add_responses(&[("cancel", "Cancel"), ("trash", "Move to Trash")]);
        dialog.set_response_appearance("trash", adw::ResponseAppearance::Destructive);
        dialog.set_close_response("cancel");
        let u = self.clone();
        dialog.connect_response(Some("trash"), move |_, _| {
            u.player.video.set_file(None::<&gio::File>);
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
                    u.toast("Moved to Trash");
                }
                Err(e) => u.toast(&format!("Could not move to Trash: {}", e.message())),
            }
        });
        dialog.present(Some(&self.window));
    }

    // ---- folders

    fn show_folders(self: &Rc<Self>) {
        let dialog = adw::PreferencesDialog::new();
        dialog.set_title("Library Folders");
        let page = adw::PreferencesPage::new();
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
        let u = self.clone();
        dialog.connect_closed(move |_| *u.folders_refresh.borrow_mut() = None);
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

    /// Test hooks for headless screenshots: CLIPS_SECTION=<game>, CLIPS_OPEN=<index>,
    /// CLIPS_SHOT=<png path> (taken after CLIPS_DELAY seconds, default 6; the app then quits).
    fn debug_hooks(self: &Rc<Self>) {
        let Ok(shot) = std::env::var("CLIPS_SHOT") else { return };
        let delay = std::env::var("CLIPS_DELAY").ok().and_then(|d| d.parse().ok()).unwrap_or(6);
        let u = self.clone();
        glib::timeout_add_seconds_local_once(delay, move || {
            if let Ok(g) = std::env::var("CLIPS_SECTION") {
                let idx = u.state.borrow().rows.iter().position(|r| matches!(r, Some(Section::Game(n)) if *n == g) || (g == "Favorites" && *r == Some(Section::Favorites)));
                if let Some(i) = idx {
                    u.sidebar.select_row(u.sidebar.row_at_index(i as i32).as_ref());
                }
            }
            if let Some(i) = std::env::var("CLIPS_OPEN").ok().and_then(|i| i.parse().ok()) {
                if let Some(c) = u.sorted.item(i).and_downcast::<ClipObject>() {
                    u.open(&c);
                }
            }
            let u2 = u.clone();
            glib::timeout_add_seconds_local_once(3, move || {
                let w = &u2.window;
                let paintable = gtk::WidgetPaintable::new(Some(w));
                let snap = gtk::Snapshot::new();
                paintable.snapshot(&snap, w.width() as f64, w.height() as f64);
                if let (Some(node), Some(renderer)) = (snap.to_node(), w.renderer()) {
                    let _ = renderer.render_texture(&node, None).save_to_png(&shot);
                }
                w.close();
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

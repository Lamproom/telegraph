//! The drawer: what came in, grouped by app, from the bar's lamp.
//!
//! Three views: Unread (everything still open, waiting and critical alerts
//! pinned on top), Waiting (the ones that need you or wait for an answer)
//! and History (the last 30 days from the store, read here off the GTK
//! thread). A search and a chip per app narrow any of them. Clear sweeps
//! routine notifications first and asks for confirmation before clearing
//! waiting or critical ones. The keys are bar-anchor's convention plus j
//! and k to move, Enter to start a T3 Code thread about one, o for the
//! app's own default action, x to dismiss, d for do not disturb and c
//! twice to clear.

use crate::card::{self, BELL, BELL_OFF, CLOSE, Errors, describe, set_class};
use crate::popups::Popups;
use crate::thread;
use bar_anchor::Anchor;
use bar_anchor::drawer::{Close, Drawer, Opening, Options, ToggleAction};
use bar_anchor::keys::{self, Nav, NavKeys, Press};
use bar_anchor::link::Link;
use bar_anchor::widgets::{self, Again, Footer, Header, Notice, Status, Tabs, Tone, label};
use gtk::prelude::*;
use gtk::{gdk, glib};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Instant;
use telegraph_core::config::Config;
use telegraph_core::model::{Level, Note, Snapshot, State};
use telegraph_core::protocol::{Event, Request};

pub enum Msg {
    /// Another app's drawer opened: close this one.
    OtherDrawerOpened,
    /// The daemon's subscription: up again, an event, or gone.
    Link(Link<Event>),
    ConfigChanged,
    /// A command failed; say why.
    Error(String),
    /// The history for a search, read off the GTK thread.
    History {
        key: String,
        notes: Vec<Note>,
    },
}

/// Telegraph's own widgets, over bar-anchor's look.
pub const APP_CSS: &str = include_str!("style.css");

/// How far back the History view reaches.
const HISTORY_DAYS: u64 = 30;
/// Most rows the History view shows.
const HISTORY_ROWS: usize = 400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Unread,
    Waiting,
    History,
}

impl View {
    const ALL: [View; 3] = [View::Unread, View::Waiting, View::History];

    fn label(self) -> &'static str {
        match self {
            View::Unread => "Unread",
            View::Waiting => "Waiting",
            View::History => "History",
        }
    }

    pub fn parse(s: &str) -> Option<View> {
        match s {
            "unread" => Some(View::Unread),
            "waiting" => Some(View::Waiting),
            "history" => Some(View::History),
            _ => None,
        }
    }
}

/// It needs you or waits on an answer: red or amber.
fn waiting(n: &Note) -> bool {
    n.is_waiting()
}

/// Every word of `query` is in its app, summary or body, any case.
fn matches(n: &Note, query: &str) -> bool {
    let hay = format!("{} {} {}", n.app_name(), n.summary, n.text()).to_lowercase();
    query
        .split_whitespace()
        .all(|w| hay.contains(&w.to_lowercase()))
}

/// Groups pre-sorted notes by app, keeping first-seen app order.
fn groups_ordered<'a>(sorted: Vec<&'a Note>) -> Vec<(String, Vec<&'a Note>)> {
    let mut out: Vec<(String, Vec<&'a Note>)> = vec![];
    for n in sorted {
        let app = n.app_name().to_string();
        match out.iter_mut().find(|(a, _)| *a == app) {
            Some((_, list)) => list.push(n),
            None => out.push((app, vec![n])),
        }
    }
    out
}

/// Notes grouped by app, the app with the newest first, newest first in
/// each.
fn groups(notes: &[Note]) -> Vec<(String, Vec<&Note>)> {
    let mut sorted: Vec<&Note> = notes.iter().collect();
    sorted.sort_by(|a, b| b.updated.cmp(&a.updated).then(b.id.cmp(&a.id)));
    groups_ordered(sorted)
}

/// Groups notes by app for `view`.
/// - `Unread`: waiting/critical groups pinned first (red before amber,
///   newest first), followed by routine groups (newest first). Keeping
///   waiting and routine in separate groups keeps an app's `Dismiss N`
///   from catching its alerts.
/// - `Waiting`: red before amber, newest first, grouped by app.
/// - `History`: newest first, grouped by app.
fn view_groups(view: View, notes: &[Note]) -> Vec<(String, Vec<&Note>, bool)> {
    match view {
        View::Unread => {
            let mut wait: Vec<&Note> = notes.iter().filter(|n| waiting(n)).collect();
            let mut routine: Vec<&Note> = notes.iter().filter(|n| !waiting(n)).collect();
            wait.sort_by(|a, b| {
                b.level()
                    .cmp(&a.level())
                    .then(b.updated.cmp(&a.updated))
                    .then(b.id.cmp(&a.id))
            });
            routine.sort_by(|a, b| b.updated.cmp(&a.updated).then(b.id.cmp(&a.id)));
            groups_ordered(wait)
                .into_iter()
                .map(|(a, l)| (a, l, true))
                .chain(
                    groups_ordered(routine)
                        .into_iter()
                        .map(|(a, l)| (a, l, false)),
                )
                .collect()
        }
        View::Waiting => {
            let mut wait: Vec<&Note> = notes.iter().collect();
            wait.sort_by(|a, b| {
                b.level()
                    .cmp(&a.level())
                    .then(b.updated.cmp(&a.updated))
                    .then(b.id.cmp(&a.id))
            });
            groups_ordered(wait)
                .into_iter()
                .map(|(a, l)| (a, l, true))
                .collect()
        }
        View::History => groups(notes)
            .into_iter()
            .map(|(a, l)| (a, l, false))
            .collect(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClearPlan {
    AllRoutine {
        count: u32,
        kept_waiting: u32,
    },
    AllWaiting {
        count: u32,
    },
    FilteredRoutine {
        ids: Vec<u32>,
        kept_waiting: usize,
        app: Option<String>,
    },
    FilteredWaiting {
        ids: Vec<u32>,
        app: Option<String>,
    },
}

impl ClearPlan {
    fn needs_confirm(&self) -> bool {
        matches!(
            self,
            ClearPlan::AllWaiting { .. } | ClearPlan::FilteredWaiting { .. }
        )
    }

    fn count(&self) -> usize {
        match self {
            ClearPlan::AllRoutine { count, .. } | ClearPlan::AllWaiting { count } => {
                *count as usize
            }
            ClearPlan::FilteredRoutine { ids, .. } | ClearPlan::FilteredWaiting { ids, .. } => {
                ids.len()
            }
        }
    }

    fn confirm_key(&self) -> String {
        match self {
            ClearPlan::AllRoutine { count, .. } => format!("all-routine:{count}"),
            ClearPlan::AllWaiting { count } => format!("all-waiting:{count}"),
            ClearPlan::FilteredRoutine { ids, .. } => {
                let list: Vec<String> = ids.iter().map(u32::to_string).collect();
                format!("filtered-routine:{}", list.join(","))
            }
            ClearPlan::FilteredWaiting { ids, .. } => {
                let list: Vec<String> = ids.iter().map(u32::to_string).collect();
                format!("filtered-waiting:{}", list.join(","))
            }
        }
    }

    fn request(&self) -> Request {
        match self {
            ClearPlan::AllRoutine { .. } => Request::ClearRoutine,
            ClearPlan::AllWaiting { .. } => Request::ClearWaiting,
            ClearPlan::FilteredRoutine { ids, .. } | ClearPlan::FilteredWaiting { ids, .. } => {
                Request::DismissMany { ids: ids.clone() }
            }
        }
    }

    fn button_label(&self, armed: bool) -> String {
        if armed && self.needs_confirm() {
            return format!("Confirm clear ({})?", self.count());
        }
        match self {
            ClearPlan::AllRoutine { count, .. } => format!("Clear routine ({count})"),
            ClearPlan::FilteredRoutine {
                ids, kept_waiting, ..
            } => {
                if *kept_waiting > 0 {
                    format!("Clear routine ({})", ids.len())
                } else {
                    format!("Clear shown ({})", ids.len())
                }
            }
            ClearPlan::AllWaiting { .. } | ClearPlan::FilteredWaiting { .. } => {
                format!("Clear waiting ({})", self.count())
            }
        }
    }

    fn tooltip(&self, armed: bool, query: &str) -> String {
        if armed && self.needs_confirm() {
            return format!(
                "Click again to dismiss {} waiting/critical notification{}",
                self.count(),
                if self.count() == 1 { "" } else { "s" }
            );
        }
        let filter_note = |app: &Option<String>| match (app.as_deref(), !query.is_empty()) {
            (Some(a), true) => format!(" from {a} matching search"),
            (Some(a), false) => format!(" from {a}"),
            (None, true) => " matching search".into(),
            (None, false) => String::new(),
        };
        match self {
            ClearPlan::AllRoutine {
                count,
                kept_waiting: 0,
            } => format!(
                "Dismiss {count} routine notification{} (c twice)",
                if *count == 1 { "" } else { "s" }
            ),
            ClearPlan::AllRoutine {
                count,
                kept_waiting,
            } => format!(
                "Dismiss {count} routine notification{}; {kept_waiting} waiting/critical stay (c twice)",
                if *count == 1 { "" } else { "s" }
            ),
            ClearPlan::AllWaiting { count } => format!(
                "Dismiss {count} waiting/critical notification{} (click or c twice)",
                if *count == 1 { "" } else { "s" }
            ),
            ClearPlan::FilteredRoutine {
                ids,
                kept_waiting: 0,
                app,
            } => format!(
                "Dismiss {} shown notification{}{} (c twice)",
                ids.len(),
                if ids.len() == 1 { "" } else { "s" },
                filter_note(app)
            ),
            ClearPlan::FilteredRoutine {
                ids,
                kept_waiting,
                app,
            } => format!(
                "Dismiss {} routine notification{}{}; {kept_waiting} waiting/critical stay (c twice)",
                ids.len(),
                if ids.len() == 1 { "" } else { "s" },
                filter_note(app)
            ),
            ClearPlan::FilteredWaiting { ids, app } => format!(
                "Dismiss {} waiting/critical notification{}{} (click or c twice)",
                ids.len(),
                if ids.len() == 1 { "" } else { "s" },
                filter_note(app)
            ),
        }
    }

    fn key_prompt(&self) -> String {
        match self {
            ClearPlan::AllRoutine {
                count,
                kept_waiting,
            } if *kept_waiting > 0 => {
                format!("Press c again to clear {count} routine ({kept_waiting} waiting stay)")
            }
            ClearPlan::AllRoutine { count, .. } => {
                format!("Press c again to clear {count} routine")
            }
            ClearPlan::FilteredRoutine {
                ids, kept_waiting, ..
            } if *kept_waiting > 0 => {
                format!(
                    "Press c again to clear {} routine ({kept_waiting} waiting stay)",
                    ids.len()
                )
            }
            ClearPlan::FilteredRoutine { ids, .. } => {
                format!("Press c again to clear {} routine", ids.len())
            }
            ClearPlan::AllWaiting { count } => {
                format!("Press c again to clear {count} waiting")
            }
            ClearPlan::FilteredWaiting { ids, .. } => {
                format!("Press c again to clear {} waiting", ids.len())
            }
        }
    }
}

fn clear_plan(
    view: View,
    snap: &Snapshot,
    shown: &[Note],
    app: Option<&str>,
    query: &str,
) -> Option<ClearPlan> {
    if view == View::History {
        return None;
    }
    if app.is_some() || !query.is_empty() {
        let mut routine_ids = vec![];
        let mut waiting_ids = vec![];
        for n in shown.iter().filter(|n| n.state == State::Unread) {
            if waiting(n) {
                waiting_ids.push(n.id);
            } else {
                routine_ids.push(n.id);
            }
        }
        let app_owned = app.map(str::to_string);
        return match view {
            View::Unread if !routine_ids.is_empty() => Some(ClearPlan::FilteredRoutine {
                ids: routine_ids,
                kept_waiting: waiting_ids.len(),
                app: app_owned,
            }),
            View::Unread | View::Waiting if !waiting_ids.is_empty() => {
                Some(ClearPlan::FilteredWaiting {
                    ids: waiting_ids,
                    app: app_owned,
                })
            }
            _ => None,
        };
    }
    let waiting_n = snap
        .waiting
        .max(snap.notes.iter().filter(|n| waiting(n)).count() as u32);
    let routine_n = snap.unread.saturating_sub(waiting_n);
    match view {
        View::Unread if routine_n > 0 => Some(ClearPlan::AllRoutine {
            count: routine_n,
            kept_waiting: waiting_n,
        }),
        View::Unread | View::Waiting if waiting_n > 0 => {
            Some(ClearPlan::AllWaiting { count: waiting_n })
        }
        _ => None,
    }
}

struct Tile {
    id: u32,
    root: gtk::Box,
}

pub struct Board {
    pub drawer: Rc<Drawer>,
    pub popups: Rc<Popups>,
    tx: async_channel::Sender<Msg>,
    errors: Errors,
    snap: RefCell<Option<Snapshot>>,
    cfg: RefCell<Config>,
    online: Cell<bool>,

    header: Header,
    notice: Notice,
    tabs: Tabs<View>,
    view: Cell<View>,
    search: gtk::SearchEntry,
    query: RefCell<String>,
    chips: gtk::FlowBox,
    app: RefCell<Option<String>>,
    count: gtk::Label,
    dnd: gtk::Button,
    clear: gtk::Button,
    scroll: gtk::ScrolledWindow,
    list: gtk::Box,
    panel: gtk::Box,

    tiles: RefCell<Vec<Tile>>,
    selected: Cell<Option<u32>>,
    /// What the list was last drawn from, so a snapshot that changes
    /// nothing shown leaves it (and its scroll and hover) alone.
    rendered: RefCell<String>,
    /// The history, and the search it answers.
    history: RefCell<Vec<Note>>,
    history_key: RefCell<String>,
    history_wanted: RefCell<String>,
    again: RefCell<Again>,
    clear_gen: Cell<u64>,
    /// Drawing a screenshot: the history comes from the snapshot.
    shooting: Cell<bool>,
}

impl Board {
    /// `layer` false draws into plain windows, for screenshots.
    pub fn new(app: &gtk::Application, tx: async_channel::Sender<Msg>, layer: bool) -> Rc<Board> {
        let (cfg, cfg_error) = Config::load();
        let (etx, erx) = async_channel::unbounded::<String>();
        {
            let tx = tx.clone();
            glib::spawn_future_local(async move {
                while let Ok(e) = erx.recv().await {
                    if tx.send(Msg::Error(e)).await.is_err() {
                        return;
                    }
                }
            });
        }

        let header = Header::new("TELEGRAPH");
        header.lamp.set_text(BELL);
        header.set_tone(Status::Idle, "quiet");
        let notice = Notice::new();
        notice
            .widget()
            .set_accessible_role(gtk::AccessibleRole::Alert);
        if let Some(e) = cfg_error {
            notice.set_standing(Some((
                &format!("Config problem, using defaults: {e}"),
                Tone::Error,
            )));
        }

        let items: Vec<(View, &str)> = View::ALL.iter().map(|v| (*v, v.label())).collect();
        let tabs = Tabs::new(&items, false);
        tabs.select(View::Unread);

        let search = gtk::SearchEntry::new();
        search.set_placeholder_text(Some("Search 30 days of notifications"));
        search.add_css_class("search");
        search.set_hexpand(true);
        search.update_property(&[gtk::accessible::Property::Label("Search")]);

        let chips = gtk::FlowBox::builder()
            .accessible_role(gtk::AccessibleRole::Group)
            .build();
        chips.set_selection_mode(gtk::SelectionMode::None);
        chips.set_max_children_per_line(12);
        chips.set_row_spacing(5);
        chips.set_column_spacing(5);
        chips.set_homogeneous(false);
        chips.add_css_class("chips");

        let line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let count = label("", &["dim", "count"]);
        count.set_hexpand(true);
        count.set_ellipsize(gtk::pango::EllipsizeMode::End);
        line.append(&count);
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        buttons.add_css_class("actions");
        let dnd = gtk::Button::with_label(&format!("{BELL_OFF}  Do not disturb"));
        dnd.set_focus_on_click(false);
        describe(&dnd, "Hold popups, apart from critical ones (d)");
        let clear = gtk::Button::with_label("Clear");
        clear.set_focus_on_click(false);
        describe(
            &clear,
            "Dismiss routine notifications first, then waiting alerts (c twice)",
        );
        buttons.append(&dnd);
        buttons.append(&clear);
        line.append(&buttons);

        let list = gtk::Box::new(gtk::Orientation::Vertical, 6);
        list.add_css_class("notes");
        let scroll = gtk::ScrolledWindow::new();
        scroll.set_hscrollbar_policy(gtk::PolicyType::Never);
        scroll.set_propagate_natural_height(true);
        scroll.set_child(Some(&list));

        let footer = Footer::new();
        footer.set_hints(&[
            // Enter and a click open the selected card; a sixth hint
            // ellipsizes the rest at every scale.
            ("j/k", "move"),
            ("x", "dismiss"),
            ("/", "search"),
            ("d", "quiet"),
            ("Esc", ""),
        ]);

        let panel = gtk::Box::new(gtk::Orientation::Vertical, 10);
        panel.add_css_class("panel");
        panel.append(&header.root);
        panel.append(notice.widget());
        panel.append(tabs.widget());
        panel.append(&search);
        panel.append(&chips);
        panel.append(&line);
        panel.append(&scroll);
        panel.append(footer.widget());

        let mut options = Options::new("telegraph", "Telegraph");
        options.layer &= layer;
        options.join_drawers = layer;
        options.plain_size = (cfg.drawer.width as i32 + 48, 900);
        options.width = cfg.drawer.width;
        options.max_height = cfg.drawer.max_height;
        options.gap = cfg.drawer.gap;
        let drawer = Drawer::new(app, &panel, options);
        bar_anchor::look::install(
            drawer.window(),
            "telegraph",
            APP_CSS,
            Some(telegraph_core::paths::style_file()),
        );
        bar_anchor::look::set_font(cfg.theme.font.as_deref());

        let popups = Popups::new(app, &cfg, etx.clone(), layer);
        // The popups share the drawer's look; its stylesheets are the
        // display's.
        popups.window().add_css_class("drawer");
        popups.window().add_css_class("telegraph");

        let b = Rc::new(Board {
            drawer,
            popups,
            tx,
            errors: etx,
            snap: RefCell::new(None),
            cfg: RefCell::new(cfg),
            online: Cell::new(false),
            header,
            notice,
            tabs,
            view: Cell::new(View::Unread),
            search,
            query: RefCell::new(String::new()),
            chips,
            app: RefCell::new(None),
            count,
            dnd,
            clear,
            scroll,
            list,
            panel,
            tiles: RefCell::new(vec![]),
            selected: Cell::new(None),
            rendered: RefCell::new(String::new()),
            history: RefCell::new(vec![]),
            history_key: RefCell::new(String::new()),
            history_wanted: RefCell::new(String::new()),
            again: RefCell::new(Again::default()),
            clear_gen: Cell::new(0),
            shooting: Cell::new(!layer),
        });
        b.connect();
        b
    }

    fn connect(self: &Rc<Self>) {
        let w = Rc::downgrade(self);
        self.tabs.connect_selected(move |v| {
            if let Some(b) = w.upgrade() {
                b.set_view(v);
            }
        });
        let w = Rc::downgrade(self);
        self.search.connect_search_changed(move |e| {
            if let Some(b) = w.upgrade() {
                b.disarm_clear();
                *b.query.borrow_mut() = e.text().trim().to_string();
                b.render();
            }
        });
        let w = Rc::downgrade(self);
        self.search.connect_stop_search(move |e| {
            e.set_text("");
            if let Some(b) = w.upgrade() {
                GtkWindowExt::set_focus(b.drawer.window(), None::<&gtk::Widget>);
            }
        });
        // Enter in the search opens the first match.
        let w = Rc::downgrade(self);
        self.search.connect_activate(move |_| {
            if let Some(b) = w.upgrade() {
                b.open_selected();
            }
        });
        let w = Rc::downgrade(self);
        self.dnd.connect_clicked(move |_| {
            if let Some(b) = w.upgrade() {
                b.send(Request::Dnd { on: None });
            }
        });
        let w = Rc::downgrade(self);
        self.clear.connect_clicked(move |_| {
            if let Some(b) = w.upgrade() {
                b.clear_clicked();
            }
        });
        let w = Rc::downgrade(self);
        keys::attach(self.drawer.window(), move |press| match w.upgrade() {
            Some(b) => b.key(press),
            None => glib::Propagation::Proceed,
        });
    }

    fn send(&self, req: Request) {
        card::send(&self.errors, req);
    }

    pub fn handle(self: &Rc<Self>, msg: Msg) {
        match msg {
            Msg::OtherDrawerOpened => {
                self.drawer.close(Close::OtherDrawer);
            }
            Msg::Link(Link::Up) => {
                self.drawer.reconnected();
            }
            Msg::Link(Link::Down) => {
                // Nothing says what may be on screen until the daemon is
                // back: every popup goes.
                self.popups.clear();
                self.online.set(false);
                self.notice.set_offline(Some(
                    "Telegraph's daemon is not running. Notifications start it again.",
                ));
            }
            Msg::Link(Link::Event(e)) => self.event(e),
            Msg::ConfigChanged => {
                let cfg = match Config::load() {
                    (cfg, None) => {
                        self.notice.set_standing(None);
                        cfg
                    }
                    (_, Some(e)) => {
                        self.notice.set_standing(Some((
                            &format!("Config problem, not applied: {e}"),
                            Tone::Error,
                        )));
                        self.cfg.borrow().clone()
                    }
                };
                bar_anchor::look::set_font(cfg.theme.font.as_deref());
                self.drawer
                    .set_geometry(cfg.drawer.width, cfg.drawer.max_height, cfg.drawer.gap);
                self.popups.set_config(&cfg);
                *self.cfg.borrow_mut() = cfg;
            }
            Msg::Error(e) => self.notice.flash(&e, Tone::Error, Tone::Error.lasts()),
            Msg::History { key, notes } => {
                if key == *self.history_wanted.borrow() {
                    *self.history.borrow_mut() = notes;
                    *self.history_key.borrow_mut() = key;
                    self.rendered.borrow_mut().clear();
                    self.render();
                }
            }
        }
    }

    fn event(self: &Rc<Self>, e: Event) {
        match e {
            Event::Snapshot { snapshot } => self.load(*snapshot),
            Event::Show { anchor } => self.show(anchor),
            Event::Toggle { anchor } => match self.drawer.toggle(true) {
                ToggleAction::Hide => self.hide(),
                ToggleAction::Open | ToggleAction::Switch => self.show(anchor),
                ToggleAction::Ignore => {}
            },
            Event::Hide => self.hide(),
            Event::HideForCapture { ms } => self.popups.cloak(ms),
            // The daemon is going away: so does everything it drew.
            Event::Quit => {
                self.popups.clear();
                self.drawer.exit(0);
            }
        }
    }

    /// A new state from the daemon: the popups follow it at once, the
    /// drawer when it is open.
    pub fn load(self: &Rc<Self>, s: Snapshot) {
        if !self.online.replace(true) {
            self.notice.set_offline(None);
        }
        self.popups.show(&s.popups);
        if self.shooting.get() {
            *self.history.borrow_mut() = s.notes.clone();
        }
        *self.snap.borrow_mut() = Some(s);
        if self.drawer.is_open() {
            self.render();
        }
    }

    fn disarm_clear(&self) {
        self.clear_gen.set(self.clear_gen.get().wrapping_add(1));
        self.again.borrow_mut().reset();
    }

    fn current_clear_plan(&self) -> Option<ClearPlan> {
        let snap = self.snap.borrow();
        let s = snap.as_ref()?;
        let shown = self.shown();
        let app = self.app.borrow();
        let query = self.query.borrow();
        clear_plan(self.view.get(), s, &shown, app.as_deref(), &query)
    }

    fn clear_clicked(self: &Rc<Self>) {
        let Some(plan) = self.current_clear_plan() else {
            return;
        };
        if !plan.needs_confirm() {
            self.disarm_clear();
            self.notice.end_flash();
            self.send(plan.request());
            return;
        }
        let key = format!("btn:{}", plan.confirm_key());
        if self.again.borrow_mut().press(&key, Instant::now()) {
            self.disarm_clear();
            self.notice.end_flash();
            self.send(plan.request());
        } else {
            let g = self.clear_gen.get().wrapping_add(1);
            self.clear_gen.set(g);
            let w = Rc::downgrade(self);
            glib::timeout_add_local_once(widgets::AGAIN, move || {
                if let Some(b) = w.upgrade()
                    && b.clear_gen.get() == g
                {
                    b.disarm_clear();
                    b.render();
                }
            });
            self.notice.flash(
                &format!("Click again to clear {} waiting", plan.count()),
                Tone::Info,
                widgets::AGAIN,
            );
            self.render();
        }
    }

    pub fn show(self: &Rc<Self>, anchor: Option<Anchor>) {
        let w = Rc::downgrade(self);
        let opening = self.drawer.open(anchor, move |_| {
            if let Some(b) = w.upgrade() {
                b.render();
            }
        });
        if opening == Opening::Fresh {
            // A fresh open starts at the top, on Unread unless it is empty
            // and something waits.
            self.disarm_clear();
            self.selected.set(None);
            self.scroll.vadjustment().set_value(0.0);
            self.rendered.borrow_mut().clear();
            self.render();
        }
    }

    fn hide(self: &Rc<Self>) {
        self.disarm_clear();
        self.drawer.close(Close::Asked);
    }

    pub fn set_view(self: &Rc<Self>, v: View) {
        self.disarm_clear();
        self.view.set(v);
        self.tabs.select(v);
        *self.app.borrow_mut() = None;
        self.selected.set(None);
        self.scroll.vadjustment().set_value(0.0);
        self.render();
    }

    fn search_active(&self) -> bool {
        self.search.has_focus() || !self.search.text().is_empty()
    }

    /// The notes the current view shows before the app chip, newest first.
    fn base(&self) -> Vec<Note> {
        let snap = self.snap.borrow();
        let query = self.query.borrow();
        let notes: Vec<Note> = match self.view.get() {
            View::Unread => snap.as_ref().map(|s| s.notes.clone()).unwrap_or_default(),
            View::Waiting => snap
                .as_ref()
                .map(|s| s.notes.iter().filter(|n| waiting(n)).cloned().collect())
                .unwrap_or_default(),
            View::History => self.history.borrow().clone(),
        };
        notes
            .into_iter()
            .filter(|n| query.is_empty() || matches(n, &query))
            .collect()
    }

    /// The notes on screen, in the order the list shows them.
    fn shown(&self) -> Vec<Note> {
        let app = self.app.borrow().clone();
        let base: Vec<Note> = self
            .base()
            .into_iter()
            .filter(|n| app.as_deref().is_none_or(|a| n.app_name() == a))
            .collect();
        view_groups(self.view.get(), &base)
            .into_iter()
            .flat_map(|(_, list, _)| list.into_iter().cloned())
            .collect()
    }

    /// Asks for the history matching the search, when it is not what is
    /// already there.
    fn want_history(&self) {
        if self.shooting.get() {
            return;
        }
        let query = self.query.borrow().clone();
        let unread = self.snap.borrow().as_ref().map(|s| s.unread).unwrap_or(0);
        // A new notification or a dismiss changes the history too.
        let stamp = self
            .snap
            .borrow()
            .as_ref()
            .and_then(|s| s.notes.iter().map(|n| n.updated).max())
            .unwrap_or(0);
        let key = format!("{query}\u{1f}{unread}\u{1f}{stamp}");
        if *self.history_key.borrow() == key || *self.history_wanted.borrow() == key {
            return;
        }
        *self.history_wanted.borrow_mut() = key.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let since = telegraph_core::now_ms().saturating_sub(HISTORY_DAYS * 86_400_000);
            let q = telegraph_core::store::Query {
                since: Some(since),
                text: Some(query).filter(|q| !q.is_empty()),
                limit: HISTORY_ROWS,
                ..Default::default()
            };
            let notes =
                match telegraph_core::store::Store::open_read(&telegraph_core::paths::db_file()) {
                    Ok(Some(store)) => match store.query(&q) {
                        Ok(rows) => rows.into_iter().map(|r| r.note).collect(),
                        Err(e) => {
                            let _ = tx.send_blocking(Msg::Error(format!("history: {e:#}")));
                            vec![]
                        }
                    },
                    Ok(None) => vec![],
                    Err(e) => {
                        let _ = tx.send_blocking(Msg::Error(format!("history: {e:#}")));
                        vec![]
                    }
                };
            let _ = tx.send_blocking(Msg::History { key, notes });
        });
    }

    fn render(self: &Rc<Self>) {
        let snap = self.snap.borrow().clone();
        let Some(s) = snap else {
            self.header.set_sub("waiting for the daemon");
            return;
        };
        if self.view.get() == View::History {
            self.want_history();
        }
        self.render_header(&s);

        let waiting_n = s
            .waiting
            .max(s.notes.iter().filter(|n| waiting(n)).count() as u32);
        self.tabs
            .set_badge(View::Unread, (s.unread > 0).then_some(s.unread), false);
        self.tabs.set_badge(
            View::Waiting,
            (waiting_n > 0).then_some(waiting_n),
            s.needs_you > 0,
        );
        set_class(&self.dnd, "active", s.dnd);
        describe(
            &self.dnd,
            if s.dnd {
                "Do not disturb is on: popups are held, apart from critical ones (d)"
            } else {
                "Hold popups, apart from critical ones (d)"
            },
        );

        self.render_chips();
        let shown = self.shown();
        let view = self.view.get();
        let app = self.app.borrow().clone();
        let query = self.query.borrow().clone();
        let plan = clear_plan(view, &s, &shown, app.as_deref(), &query);
        self.clear.set_visible(view != View::History);
        if view != View::History {
            let armed_key = self
                .again
                .borrow()
                .armed(Instant::now())
                .map(str::to_string);
            let armed = plan.as_ref().is_some_and(|p| {
                p.needs_confirm()
                    && armed_key.as_deref() == Some(format!("btn:{}", p.confirm_key()).as_str())
            });
            if armed_key.as_deref().is_some_and(|k| k.starts_with("btn:")) && !armed {
                self.disarm_clear();
            }
            self.clear.set_sensitive(plan.is_some());
            let label_text = plan
                .as_ref()
                .map(|p| p.button_label(armed))
                .unwrap_or_else(|| {
                    if view == View::Waiting {
                        "Clear waiting".into()
                    } else {
                        "Clear".into()
                    }
                });
            self.clear.set_label(&label_text);
            let tip = plan
                .as_ref()
                .map(|p| p.tooltip(armed, &query))
                .unwrap_or_else(|| "Nothing to clear".into());
            describe(&self.clear, &tip);
            let is_routine = plan.as_ref().is_some_and(|p| !p.needs_confirm());
            let is_waiting = plan.as_ref().is_some_and(ClearPlan::needs_confirm);
            set_class(&self.clear, "clear-routine", is_routine);
            set_class(&self.clear, "clear-waiting", is_waiting && !armed);
            set_class(&self.clear, "danger", armed);
        }
        let mut sig = format!("{:?}|{:?}|", self.view.get(), self.app.borrow());
        for n in &shown {
            sig.push_str(&format!("{}:{}:{:?}:{},", n.id, n.updated, n.state, n.live));
        }
        let apps = {
            let mut a: Vec<&str> = shown.iter().map(|n| n.app_name()).collect();
            a.sort();
            a.dedup();
            a.len()
        };
        self.count.set_text(&match (shown.len(), apps) {
            (0, _) => String::new(),
            (1, _) => "1 notification".into(),
            (n, 1) => format!("{n} notifications"),
            (n, a) => format!("{n} notifications from {a} apps"),
        });
        if *self.rendered.borrow() != sig {
            *self.rendered.borrow_mut() = sig;
            self.build_list(&shown);
        }
        // The selection stays on its notification, or the nearest one.
        if let Some(id) = self.selected.get()
            && !shown.iter().any(|n| n.id == id)
        {
            self.selected.set(None);
        }
        self.mark_selected();
    }

    fn render_header(&self, s: &Snapshot) {
        self.header
            .lamp
            .set_text(if s.dnd { BELL_OFF } else { BELL });
        let (status, chip) = match s.level {
            Level::Red => (Status::Stop, "needs you"),
            Level::Amber => (Status::Caution, "waiting"),
            Level::Frost => (Status::Frost, "unread"),
            Level::Quiet => (Status::Idle, "quiet"),
        };
        let (status, chip) = if s.dnd && s.level < Level::Red {
            (Status::Caution, "do not disturb")
        } else {
            (status, chip)
        };
        self.header.set_tone(status, chip);
        let mut sub = match s.unread {
            0 => "nothing unread".to_string(),
            1 => "1 unread".to_string(),
            n => format!("{n} unread"),
        };
        if s.needs_you > 0 {
            sub.push_str(&format!(" \u{b7} {} need you", s.needs_you));
        }
        if s.dnd {
            sub.push_str(" \u{b7} popups held");
        }
        self.header.set_sub(&sub);
    }

    /// A chip per app in the view, with its count, and All.
    fn render_chips(self: &Rc<Self>) {
        let base = self.base();
        let mut apps: Vec<(String, usize)> = vec![];
        for (app, list) in groups(&base) {
            apps.push((app, list.len()));
        }
        let picked = self.app.borrow().clone();
        if picked
            .as_deref()
            .is_some_and(|p| !apps.iter().any(|(a, _)| a == p))
        {
            *self.app.borrow_mut() = None;
        }
        let picked = self.app.borrow().clone();
        while let Some(c) = self.chips.first_child() {
            self.chips.remove(&c);
        }
        if apps.len() < 2 {
            self.chips.set_visible(false);
            return;
        }
        self.chips.set_visible(true);
        let all = std::iter::once((None, format!("All {}", base.len())));
        let each = apps
            .iter()
            .map(|(a, n)| (Some(a.clone()), format!("{a} {n}")));
        for (app, text) in all.chain(each) {
            let b = gtk::Button::with_label(&text);
            b.add_css_class("chip");
            b.set_focus_on_click(false);
            set_class(&b, "active", app == picked);
            let w = Rc::downgrade(self);
            b.connect_clicked(move |_| {
                if let Some(d) = w.upgrade() {
                    d.disarm_clear();
                    *d.app.borrow_mut() = app.clone();
                    d.selected.set(None);
                    d.render();
                }
            });
            let child = gtk::FlowBoxChild::builder()
                .accessible_role(gtk::AccessibleRole::Presentation)
                .build();
            child.set_focusable(false);
            child.set_child(Some(&b));
            self.chips.insert(&child, -1);
        }
    }

    fn build_list(self: &Rc<Self>, shown: &[Note]) {
        widgets::clear(&self.list);
        self.tiles.borrow_mut().clear();
        if shown.is_empty() {
            let text = match (self.view.get(), self.query.borrow().is_empty()) {
                (_, false) => "Nothing matches.",
                (View::Unread, true) => "Nothing unread. New notifications land here.",
                (View::Waiting, true) => "Nothing waits on you.",
                (View::History, true) => "No notifications in the last 30 days.",
            };
            self.list.append(&widgets::empty(text));
            return;
        }
        let history = self.view.get() == View::History;
        let now = telegraph_core::now_ms();
        for (app, notes, is_waiting_group) in view_groups(self.view.get(), shown) {
            let head = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            head.add_css_class("group");
            let name = label(&app.to_uppercase(), &["section"]);
            name.set_hexpand(true);
            name.set_ellipsize(gtk::pango::EllipsizeMode::End);
            head.append(&name);
            let open: Vec<u32> = notes
                .iter()
                .filter(|n| n.state == State::Unread)
                .map(|n| n.id)
                .collect();
            if !history && !is_waiting_group && open.len() > 1 {
                let b = gtk::Button::with_label(&format!("Dismiss {}", open.len()));
                b.add_css_class("flat-chip");
                b.set_focus_on_click(false);
                describe(
                    &b,
                    &format!("Dismiss every routine notification from {app}"),
                );
                let errors = self.errors.clone();
                b.connect_clicked(move |_| {
                    card::send(&errors, Request::DismissMany { ids: open.clone() });
                });
                head.append(&b);
            }
            self.list.append(&head);
            for n in notes {
                let tile = self.tile(n, now, history);
                self.list.append(&tile);
                self.tiles.borrow_mut().push(Tile {
                    id: n.id,
                    root: tile,
                });
            }
        }
    }

    fn tile(self: &Rc<Self>, n: &Note, now: u64, history: bool) -> gtk::Box {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
        root.add_css_class("tile");
        root.add_css_class("note");
        if let Some(c) = card::level_class(n.level()).filter(|_| n.state == State::Unread) {
            root.add_css_class(c);
        }
        if n.state != State::Unread {
            root.add_css_class("read");
        }
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        top.append(&card::picture(n, 28));
        let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
        text.set_hexpand(true);
        let head = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let summary = card::summary(n, 2);
        summary.add_css_class("name");
        summary.set_hexpand(true);
        head.append(&summary);
        if history && n.state != State::Unread {
            head.append(&label(n.state.as_str(), &["badge"]));
        }
        let when = if history {
            telegraph_core::time::stamp(now, n.updated)
        } else {
            telegraph_core::time::ago(now, n.updated)
        };
        let time = label(&when, &["sub", "time"]);
        time.set_valign(gtk::Align::Start);
        head.append(&time);
        text.append(&head);
        if let Some(b) = card::body(n, 3) {
            b.add_css_class("sub");
            text.append(&b);
        }
        top.append(&text);
        if n.state == State::Unread {
            let close = gtk::Button::with_label(CLOSE);
            close.add_css_class("close");
            close.set_focus_on_click(false);
            close.set_valign(gtk::Align::Start);
            describe(&close, "Dismiss (x)");
            let (errors, id) = (self.errors.clone(), n.id);
            close.connect_clicked(move |_| card::send(&errors, Request::Dismiss { id }));
            top.append(&close);
        }
        root.append(&top);
        if let Some(p) = card::progress(n) {
            root.append(&p);
        }
        if n.state == State::Unread {
            let w = Rc::downgrade(self);
            let after = move || {
                if let Some(b) = w.upgrade() {
                    b.hide();
                }
            };
            if let Some(row) = card::actions(n, &self.errors, after) {
                root.append(&row);
            }
        }
        if n.state == State::Unread && n.live && n.has_default() {
            root.set_cursor_from_name(Some("pointer"));
            let click = gtk::GestureClick::new();
            let (w, id) = (Rc::downgrade(self), n.id);
            click.connect_released(move |_, _, _, _| {
                if let Some(b) = w.upgrade() {
                    b.selected.set(Some(id));
                    b.act_on_selected();
                }
            });
            root.add_controller(click);
        }
        root
    }

    fn mark_selected(&self) {
        let sel = self.selected.get();
        for t in self.tiles.borrow().iter() {
            set_class(&t.root, "selected", Some(t.id) == sel);
        }
    }

    /// Moves the selection by `by` and scrolls it into view.
    fn step(&self, by: i32) {
        let ids: Vec<u32> = self.tiles.borrow().iter().map(|t| t.id).collect();
        if ids.is_empty() {
            return;
        }
        let at = self
            .selected
            .get()
            .and_then(|id| ids.iter().position(|i| *i == id));
        let next = match at {
            None if by > 0 => 0,
            None => ids.len() - 1,
            Some(i) => (i as i32 + by).clamp(0, ids.len() as i32 - 1) as usize,
        };
        self.selected.set(Some(ids[next]));
        self.mark_selected();
        if let Some(t) = self.tiles.borrow().get(next)
            && let Some(r) = t.root.compute_bounds(&self.list)
        {
            let adj = self.scroll.vadjustment();
            let top = r.y() as f64 - 28.0;
            let bottom = (r.y() + r.height()) as f64 + 8.0;
            adj.set_value(widgets::reveal(adj.value(), adj.page_size(), top, bottom));
        }
    }

    fn selected_note(&self) -> Option<Note> {
        let shown = self.shown();
        match self.selected.get() {
            Some(id) => shown.into_iter().find(|n| n.id == id),
            // With nothing picked, Enter takes the first.
            None => shown.into_iter().next(),
        }
    }

    /// Enter: a T3 Code thread about it, left as a draft. This needs only its
    /// text, so it works on history too, and it ends nothing: the app still
    /// waits for its answer. Without T3 Code, its default action.
    fn open_selected(self: &Rc<Self>) {
        if !thread::available() {
            self.act_on_selected();
            return;
        }
        let Some(n) = self.selected_note() else {
            return;
        };
        thread::start(&n, self.drawer.window(), &self.errors);
        self.hide();
    }

    /// Its default action, and the drawer closes for the app it brings up.
    fn act_on_selected(self: &Rc<Self>) {
        let Some(n) = self.selected_note() else {
            return;
        };
        if n.state != State::Unread {
            return;
        }
        if !n.live {
            self.notice.flash(
                &format!(
                    "{} sent this before Telegraph last started and no longer listens for it",
                    n.app_name()
                ),
                Tone::Info,
                Tone::Info.lasts(),
            );
            return;
        }
        if !n.has_default() {
            let what = match n.buttons().len() {
                0 => format!("{} gave this no action", n.app_name()),
                _ => "Pick one of its buttons".to_string(),
            };
            self.notice.flash(&what, Tone::Info, Tone::Info.lasts());
            return;
        }
        self.send(Request::Invoke {
            id: n.id,
            action: "default".into(),
        });
        self.hide();
    }

    fn dismiss_selected(&self) {
        let Some(n) = self.selected_note() else {
            return;
        };
        if n.state != State::Unread {
            return;
        }
        // The selection moves to the next one before the list changes.
        let ids: Vec<u32> = self.tiles.borrow().iter().map(|t| t.id).collect();
        if let Some(i) = ids.iter().position(|id| *id == n.id) {
            let next = ids
                .get(i + 1)
                .or_else(|| i.checked_sub(1).and_then(|j| ids.get(j)));
            self.selected.set(next.copied());
        }
        self.send(Request::Dismiss { id: n.id });
    }

    fn nav_keys(&self) -> NavKeys {
        NavKeys {
            tabs: View::ALL.len(),
            filter: true,
            nested: self.search_active() || self.app.borrow().is_some(),
            typing: false,
        }
    }

    fn key(self: &Rc<Self>, press: Press) -> glib::Propagation {
        if let Some(nav) = press.nav(self.nav_keys()) {
            match nav {
                Nav::Close => {
                    self.drawer.close(Close::Escape);
                }
                Nav::Back if self.search_active() => {
                    self.search.set_text("");
                    GtkWindowExt::set_focus(self.drawer.window(), None::<&gtk::Widget>);
                }
                Nav::Back => {
                    *self.app.borrow_mut() = None;
                    self.render();
                }
                Nav::Tab(i) => {
                    if let Some(v) = self.tabs.nth(i) {
                        self.set_view(v);
                    }
                }
                Nav::NextTab | Nav::PrevTab => {
                    let by = if nav == Nav::NextTab { 1 } else { -1 };
                    if let Some(v) = self.tabs.step(by) {
                        self.set_view(v);
                    }
                }
                Nav::Filter => {
                    self.search.grab_focus();
                }
            }
            return glib::Propagation::Stop;
        }
        match press.key {
            gdk::Key::Down => self.step(1),
            gdk::Key::Up => self.step(-1),
            gdk::Key::Return | gdk::Key::KP_Enter if press.fresh && !press.in_entry => {
                self.open_selected()
            }
            _ if press.in_entry => return glib::Propagation::Proceed,
            gdk::Key::j => self.step(1),
            gdk::Key::k => self.step(-1),
            gdk::Key::o if press.fresh => self.act_on_selected(),
            gdk::Key::x | gdk::Key::Delete => self.dismiss_selected(),
            gdk::Key::d => self.send(Request::Dnd { on: None }),
            gdk::Key::c => {
                let Some(plan) = self.current_clear_plan() else {
                    return glib::Propagation::Stop;
                };
                let was_btn = self
                    .again
                    .borrow()
                    .armed(Instant::now())
                    .is_some_and(|k| k.starts_with("btn:"));
                let key = format!("key:{}", plan.confirm_key());
                if self.again.borrow_mut().press(&key, Instant::now()) {
                    self.disarm_clear();
                    self.notice.end_flash();
                    self.send(plan.request());
                } else {
                    self.notice
                        .flash(&plan.key_prompt(), Tone::Info, widgets::AGAIN);
                    if was_btn {
                        self.render();
                    }
                }
            }
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    }

    /// Screenshot mode: opens on `view` and saves the panel.
    pub fn shoot(self: &Rc<Self>, out: std::path::PathBuf, app: gtk::Application) {
        self.drawer.spring().settle();
        card::capture(self.panel.clone().upcast(), out, app);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(id: u32, app: &str, updated: u64) -> Note {
        Note {
            id,
            app: app.into(),
            summary: format!("s{id}"),
            body: "Hello <b>there</b>".into(),
            icon: None,
            image: None,
            actions: vec![],
            urgency: Default::default(),
            category: None,
            desktop_entry: None,
            timeout: -1,
            resident: false,
            transient: false,
            progress: None,
            at: updated,
            updated,
            state: State::Unread,
            live: true,
        }
    }

    #[test]
    fn grouped_newest_first() {
        let notes = vec![
            note(1, "mail", 10),
            note(2, "chat", 30),
            note(3, "mail", 40),
            note(4, "chat", 20),
        ];
        let g = groups(&notes);
        let ids: Vec<(String, Vec<u32>)> = g
            .into_iter()
            .map(|(a, l)| (a, l.into_iter().map(|n| n.id).collect()))
            .collect();
        assert_eq!(
            ids,
            vec![("mail".into(), vec![3, 1]), ("chat".into(), vec![2, 4])]
        );
    }

    #[test]
    fn search_words() {
        let n = note(1, "Mail", 1);
        assert!(matches(&n, "mail there"));
        assert!(matches(&n, "THERE"));
        assert!(!matches(&n, "mail nowhere"));
        // Markup is not text.
        assert!(!matches(&n, "<b>"));
    }

    fn crit_note(id: u32, app: &str, updated: u64) -> Note {
        Note {
            urgency: telegraph_core::model::Urgency::Critical,
            ..note(id, app, updated)
        }
    }

    fn wait_note(id: u32, app: &str, updated: u64) -> Note {
        Note {
            timeout: 0,
            actions: vec![telegraph_core::model::Action {
                key: "reply".into(),
                label: "Reply".into(),
            }],
            ..note(id, app, updated)
        }
    }

    #[test]
    fn view_groups_pins_alerts_and_separates_mixed_app() {
        let notes = vec![
            note(1, "mail", 100),
            wait_note(2, "chat", 20),
            crit_note(3, "mail", 10),
            note(4, "chat", 90),
        ];
        let g = view_groups(View::Unread, &notes);
        let summary: Vec<(&str, Vec<u32>, bool)> = g
            .iter()
            .map(|(a, l, w)| (a.as_str(), l.iter().map(|n| n.id).collect(), *w))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("mail", vec![3], true),
                ("chat", vec![2], true),
                ("mail", vec![1], false),
                ("chat", vec![4], false),
            ]
        );
        let wait_notes = [wait_note(2, "chat", 20), crit_note(3, "mail", 10)];
        let wg = view_groups(View::Waiting, &wait_notes);
        assert_eq!(wg[0].0, "mail");
        assert_eq!(wg[1].0, "chat");
        let hg = view_groups(View::History, &notes);
        assert_eq!(hg[0].1[0].id, 1);
        assert!(hg.iter().all(|(_, _, w)| !w));
    }

    #[test]
    fn clear_plan_two_tier_and_filtered() {
        let mixed = vec![
            crit_note(1, "pager", 30),
            wait_note(2, "chat", 20),
            note(3, "chat", 15),
            note(4, "mail", 10),
        ];
        let snap = Snapshot {
            unread: 4,
            needs_you: 1,
            waiting: 2,
            notes: mixed.clone(),
            ..Default::default()
        };
        let p = clear_plan(View::Unread, &snap, &mixed, None, "").unwrap();
        assert_eq!(
            p,
            ClearPlan::AllRoutine {
                count: 2,
                kept_waiting: 2
            }
        );
        assert!(!p.needs_confirm());
        assert_eq!(p.button_label(false), "Clear routine (2)");
        assert_eq!(p.request(), Request::ClearRoutine);

        let pw = clear_plan(View::Waiting, &snap, &mixed[..2], None, "").unwrap();
        assert_eq!(pw, ClearPlan::AllWaiting { count: 2 });
        assert!(pw.needs_confirm());
        assert_eq!(pw.button_label(false), "Clear waiting (2)");
        assert_eq!(pw.button_label(true), "Confirm clear (2)?");
        assert_eq!(pw.request(), Request::ClearWaiting);

        assert!(clear_plan(View::History, &snap, &mixed, None, "").is_none());

        // Only waiting left on Unread -> switches to Clear waiting.
        let wait_only = mixed[..2].to_vec();
        let snap_wait = Snapshot {
            unread: 2,
            needs_you: 1,
            waiting: 2,
            notes: wait_only.clone(),
            ..Default::default()
        };
        let p = clear_plan(View::Unread, &snap_wait, &wait_only, None, "").unwrap();
        assert_eq!(p, ClearPlan::AllWaiting { count: 2 });

        // Only routine left on Unread.
        let rout_only = mixed[2..].to_vec();
        let snap_rout = Snapshot {
            unread: 2,
            notes: rout_only.clone(),
            ..Default::default()
        };
        let p = clear_plan(View::Unread, &snap_rout, &rout_only, None, "").unwrap();
        assert_eq!(
            p,
            ClearPlan::AllRoutine {
                count: 2,
                kept_waiting: 0
            }
        );

        // Empty snapshot.
        assert!(clear_plan(View::Unread, &Snapshot::default(), &[], None, "").is_none());

        // Filtered by mixed app ("chat" has 1 waiting + 1 routine).
        let chat = vec![mixed[1].clone(), mixed[2].clone()];
        let p = clear_plan(View::Unread, &snap, &chat, Some("chat"), "").unwrap();
        assert_eq!(
            p,
            ClearPlan::FilteredRoutine {
                ids: vec![3],
                kept_waiting: 1,
                app: Some("chat".into())
            }
        );
        assert_eq!(p.button_label(false), "Clear routine (1)");
        assert_eq!(p.request(), Request::DismissMany { ids: vec![3] });

        // Filtered by routine-only app ("mail").
        let mail = vec![mixed[3].clone()];
        let p = clear_plan(View::Unread, &snap, &mail, Some("mail"), "").unwrap();
        assert_eq!(p.button_label(false), "Clear shown (1)");
        assert!(!p.needs_confirm());

        // Filtered by waiting-only app ("pager").
        let pager = vec![mixed[0].clone()];
        let p = clear_plan(View::Unread, &snap, &pager, Some("pager"), "").unwrap();
        assert_eq!(
            p,
            ClearPlan::FilteredWaiting {
                ids: vec![1],
                app: Some("pager".into())
            }
        );
        assert!(p.needs_confirm());

        // Filtered by search query.
        let p = clear_plan(View::Unread, &snap, &mail, None, "mail").unwrap();
        assert_eq!(
            p,
            ClearPlan::FilteredRoutine {
                ids: vec![4],
                kept_waiting: 0,
                app: None
            }
        );
    }
}

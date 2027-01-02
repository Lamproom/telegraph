//! The drawer: what came in, grouped by app, from the bar's lamp.
//!
//! Three views: Unread (everything still open, waiting and critical alerts
//! pinned on top), Waiting (the ones that need you or wait for an answer)
//! and History (`history.keep_days` from the store, read here off the GTK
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
use bar_anchor::kit;
use bar_anchor::link::Link;
use bar_anchor::widgets::{self, Again, Header, Notice, Status, Tabs, Tone, label};
use gtk::prelude::*;
use gtk::{gdk, glib};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Instant;
use telegraph_core::bar::{BELL_SLEEP, SHARE_QUIET};
use telegraph_core::config::Config;
use telegraph_core::model::{Level, Note, Shown, Snapshot, State};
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

/// Most rows the History view fetches.
const HISTORY_ROWS: usize = 400;
/// Rows built per page before clicking "Load more".
const PAGE: usize = 40;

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

/// Lowercase search terms parsed once per filter pass.
fn query_terms(query: &str) -> Vec<String> {
    query.split_whitespace().map(str::to_lowercase).collect()
}

/// Every pre-lowercased word in `terms` is in its app, summary or body.
fn matches_terms(n: &Note, terms: &[String]) -> bool {
    if terms.is_empty() {
        return true;
    }
    let hay = format!("{} {} {}", n.app_name(), n.summary, n.text()).to_lowercase();
    terms.iter().all(|w| hay.contains(w.as_str()))
}

/// Every word of `query` is in its app, summary or body, any case.
#[cfg(test)]
fn matches(n: &Note, query: &str) -> bool {
    matches_terms(n, &query_terms(query))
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
fn groups_refs<'a>(notes: &[&'a Note]) -> Vec<(String, Vec<&'a Note>)> {
    let mut sorted: Vec<&'a Note> = notes.to_vec();
    sorted.sort_by(|a, b| b.updated.cmp(&a.updated).then(b.id.cmp(&a.id)));
    groups_ordered(sorted)
}

#[cfg(test)]
fn groups(notes: &[Note]) -> Vec<(String, Vec<&Note>)> {
    let refs: Vec<&Note> = notes.iter().collect();
    groups_refs(&refs)
}

/// Groups notes by app for `view`.
/// - `Unread`: waiting/critical groups pinned first (red before amber,
///   newest first), followed by routine groups (newest first). Keeping
///   waiting and routine in separate groups keeps an app's `Dismiss N`
///   from catching its alerts.
/// - `Waiting`: red before amber, newest first, grouped by app.
/// - `History`: newest first, grouped by app.
fn view_groups_refs<'a>(view: View, notes: &[&'a Note]) -> Vec<(String, Vec<&'a Note>, bool)> {
    match view {
        View::Unread => {
            let mut wait: Vec<&'a Note> = notes.iter().copied().filter(|n| waiting(n)).collect();
            let mut routine: Vec<&'a Note> =
                notes.iter().copied().filter(|n| !waiting(n)).collect();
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
            let mut wait: Vec<&'a Note> = notes.to_vec();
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
        View::History => groups_refs(notes)
            .into_iter()
            .map(|(a, l)| (a, l, false))
            .collect(),
    }
}

#[cfg(test)]
fn view_groups(view: View, notes: &[Note]) -> Vec<(String, Vec<&Note>, bool)> {
    let refs: Vec<&Note> = notes.iter().collect();
    view_groups_refs(view, &refs)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClearPlan {
    AllRoutine {
        count: u32,
        kept_waiting: u32,
    },
    AllWaiting {
        count: u32,
        /// Which ones, when the snapshot has them all.
        ids: Vec<u32>,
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
            ClearPlan::AllRoutine { count, .. } | ClearPlan::AllWaiting { count, .. } => {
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
            // By id: an alert that came since the first press asks again.
            ClearPlan::AllWaiting { count, ids } => format!("all-waiting:{count}:{ids:?}"),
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
            // Only what was confirmed, not what arrives on the way.
            ClearPlan::AllWaiting { count, ids } if ids.len() == *count as usize => {
                Request::DismissMany { ids: ids.clone() }
            }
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
            ClearPlan::AllWaiting { count, .. } => format!(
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
            ClearPlan::AllWaiting { count, .. } => {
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
    shown: &[&Note],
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
    let mut ids: Vec<u32> = snap
        .notes
        .iter()
        .filter(|n| waiting(n))
        .map(|n| n.id)
        .collect();
    ids.sort_unstable();
    let waiting_n = snap.waiting.max(ids.len() as u32);
    let routine_n = snap.unread.saturating_sub(waiting_n);
    match view {
        View::Unread if routine_n > 0 => Some(ClearPlan::AllRoutine {
            count: routine_n,
            kept_waiting: waiting_n,
        }),
        View::Unread | View::Waiting if waiting_n > 0 => Some(ClearPlan::AllWaiting {
            count: waiting_n,
            ids,
        }),
        _ => None,
    }
}

struct Tile {
    id: u32,
    /// What it was built from, and for which kind of view, to tell whether
    /// it can stay.
    built: Note,
    history: bool,
    missing_image: bool,
    time: gtk::Label,
    root: gtk::Box,
}

/// How long ago, or in the history when, `n` last changed.
fn when(n: &Note, now: u64, history: bool) -> String {
    if history {
        telegraph_core::time::stamp(now, n.updated)
    } else {
        telegraph_core::time::ago(now, n.updated)
    }
}

/// Makes `want` the children of `b`, in order. Widgets that stay are not
/// touched, so the pointer and the scroll position stay with them.
fn arrange(b: &gtk::Box, want: &[gtk::Widget]) {
    let keep: std::collections::HashSet<&gtk::Widget> = want.iter().collect();
    let mut child = b.first_child();
    while let Some(c) = child {
        child = c.next_sibling();
        if !keep.contains(&c) {
            b.remove(&c);
        }
    }
    let mut prev: Option<&gtk::Widget> = None;
    for w in want {
        if w.parent().is_none() {
            b.insert_child_after(w, prev);
        } else {
            b.reorder_child_after(w, prev);
        }
        prev = Some(w);
    }
}

/// The history's rows, each open one as the daemon has it: a row says
/// nothing about whether the app still listens.
fn with_live<'a>(history: &'a [Note], open: &'a [Note]) -> Vec<&'a Note> {
    let open: std::collections::HashMap<u32, &Note> = open.iter().map(|n| (n.id, n)).collect();
    history
        .iter()
        .map(|n| match open.get(&n.id) {
            Some(o) if n.state == State::Unread => *o,
            _ => n,
        })
        .collect()
}

/// The search field's hint.
fn search_hint(keep_days: u32) -> String {
    format!("Search {} of notifications", days(keep_days))
}

fn days(n: u32) -> String {
    format!("{n} day{}", if n == 1 { "" } else { "s" })
}

struct ChipButton {
    app: Option<String>,
    count: usize,
    button: gtk::Button,
}

struct PendingInvoke {
    id: u32,
    action: String,
    token: Option<String>,
    focus_desktop_entry: Option<String>,
}

pub struct Board {
    pub drawer: Rc<Drawer>,
    pub popups: Rc<Popups>,
    tx: async_channel::Sender<Msg>,
    errors: Errors,
    snap: RefCell<Option<Snapshot>>,
    cfg: RefCell<Config>,
    online: Cell<bool>,
    /// What is wrong with the config, until it is fixed.
    config_error: RefCell<Option<String>>,

    header: Header,
    notice: Notice,
    tabs: Tabs<View>,
    view: Cell<View>,
    search: gtk::SearchEntry,
    query: RefCell<String>,
    chips: kit::WrapBox,
    chip_buttons: RefCell<Vec<ChipButton>>,
    app: RefCell<Option<String>>,
    count: gtk::Label,
    dnd: gtk::Button,
    clear: gtk::Button,
    scroll: gtk::ScrolledWindow,
    list: gtk::Box,
    panel: gtk::Box,

    tiles: RefCell<Vec<Tile>>,
    selected: Cell<Option<u32>>,
    /// Cached clear plan computed during the last render pass.
    cached_clear_plan: RefCell<Option<ClearPlan>>,
    /// What the list was last drawn from, so a snapshot that changes
    /// nothing shown leaves it (and its scroll and hover) alone.
    rendered: RefCell<String>,
    /// The history, and the search it answers.
    history: RefCell<Vec<Note>>,
    history_key: RefCell<String>,
    history_wanted: RefCell<String>,
    /// Counts the daemon's word that the history on disk changed.
    history_rev: Cell<u64>,
    rows_shown: Cell<usize>,
    again: RefCell<Again>,
    clear_gen: Cell<u64>,
    pending_invoke: RefCell<Option<PendingInvoke>>,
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
        let config_error = cfg_error.map(|e| format!("Config problem, using defaults: {e}"));
        if let Some(e) = &config_error {
            notice.set_standing(Some((e, Tone::Error)));
        }

        let items: Vec<(View, &str)> = View::ALL.iter().map(|v| (*v, v.label())).collect();
        let tabs = Tabs::new(&items, true);
        tabs.set_compact(true);
        tabs.select(View::Unread);

        let search = gtk::SearchEntry::new();
        search.set_placeholder_text(Some(&search_hint(cfg.history.keep_days)));
        search.add_css_class("search");
        search.set_hexpand(true);
        search.update_property(&[gtk::accessible::Property::Label("Search")]);

        let chips = kit::WrapBox::new(5, 5);
        chips.set_accessible_role(gtk::AccessibleRole::Group);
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

        let footer = gtk::Box::new(gtk::Orientation::Vertical, 0);
        footer.add_css_class("footer");
        let enter: &[(&str, &str)] = if thread::available() {
            &[("Enter", "ask T3 Code"), ("o", "open")]
        } else {
            &[("Enter", "open")]
        };
        let rest = [
            ("j/k", "move"),
            ("x", "dismiss"),
            ("c c", "clear"),
            ("/", "search"),
            ("d", "do not disturb"),
            ("Esc", "close"),
        ];
        footer.append(&kit::footer_hints(&[enter, &rest].concat()));

        let panel = gtk::Box::new(gtk::Orientation::Vertical, 10);
        panel.add_css_class("panel");
        panel.append(&header.root);
        panel.append(notice.widget());
        panel.append(tabs.widget());
        panel.append(&search);
        panel.append(&chips);
        panel.append(&line);
        panel.append(&scroll);
        panel.append(&footer);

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
            config_error: RefCell::new(config_error),
            header,
            notice,
            tabs,
            view: Cell::new(View::Unread),
            search,
            query: RefCell::new(String::new()),
            chips,
            chip_buttons: RefCell::new(vec![]),
            app: RefCell::new(None),
            count,
            dnd,
            clear,
            scroll,
            list,
            panel,
            tiles: RefCell::new(vec![]),
            selected: Cell::new(None),
            cached_clear_plan: RefCell::new(None),
            rendered: RefCell::new(String::new()),
            history: RefCell::new(vec![]),
            history_key: RefCell::new(String::new()),
            history_wanted: RefCell::new(String::new()),
            history_rev: Cell::new(0),
            rows_shown: Cell::new(PAGE),
            again: RefCell::new(Again::default()),
            clear_gen: Cell::new(0),
            pending_invoke: RefCell::new(None),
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
                b.rows_shown.set(PAGE);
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
        let w = Rc::downgrade(self);
        self.drawer.on_hidden(move || {
            let Some(b) = w.upgrade() else { return };
            if b.drawer.is_open() {
                return;
            }
            b.flush_pending_invoke(true);
            widgets::clear(&b.list);
            b.tiles.borrow_mut().clear();
            b.chips.clear();
            b.chip_buttons.borrow_mut().clear();
            b.history.borrow_mut().clear();
            b.history_key.borrow_mut().clear();
            b.history_wanted.borrow_mut().clear();
            b.rows_shown.set(PAGE);
            b.rendered.borrow_mut().clear();
            *b.cached_clear_plan.borrow_mut() = None;
            b.view.set(View::Unread);
            b.tabs.select(View::Unread);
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
                        *self.config_error.borrow_mut() = None;
                        cfg
                    }
                    (_, Some(e)) => {
                        *self.config_error.borrow_mut() =
                            Some(format!("Config problem, not applied: {e}"));
                        self.cfg.borrow().clone()
                    }
                };
                self.sync_standing();
                self.search
                    .set_placeholder_text(Some(&search_hint(cfg.history.keep_days)));
                bar_anchor::look::set_font(cfg.theme.font.as_deref());
                self.drawer
                    .set_geometry(cfg.drawer.width, cfg.drawer.max_height, cfg.drawer.gap);
                self.popups.set_config(&cfg);
                self.popups.set_scale(&bar_anchor::config::Config::load());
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
            Event::Popups { popups } => self.load_popups(popups),
            Event::Show { anchor } => self.show(anchor),
            Event::Toggle { anchor } => match self.drawer.toggle(true) {
                ToggleAction::Hide => self.hide(),
                ToggleAction::Open | ToggleAction::Switch => self.show(anchor),
                ToggleAction::Ignore => {}
            },
            Event::Hide => self.hide(),
            Event::History => {
                self.history_rev.set(self.history_rev.get().wrapping_add(1));
                if self.drawer.is_open() && self.view.get() == View::History {
                    self.want_history();
                }
            }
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
        self.sync_standing();
        if self.drawer.is_open() {
            self.render();
        }
    }

    /// The line that stays: a config problem first, then the daemon's own.
    fn sync_standing(&self) {
        let snap = self.snap.borrow();
        let problems = snap.iter().flat_map(|s| s.problems.iter().cloned());
        let said: Vec<String> = self
            .config_error
            .borrow()
            .iter()
            .cloned()
            .chain(problems)
            .collect();
        let said = said.join("\n");
        self.notice
            .set_standing((!said.is_empty()).then_some((said.as_str(), Tone::Error)));
    }

    /// Popup-only update: unread notifications and counters did not change.
    pub fn load_popups(self: &Rc<Self>, popups: Vec<Shown>) {
        if !self.online.replace(true) {
            self.notice.set_offline(None);
        }
        self.popups.show(&popups);
        if let Some(s) = self.snap.borrow_mut().as_mut() {
            s.popups = popups;
        }
    }

    fn disarm_clear(&self) {
        self.clear_gen.set(self.clear_gen.get().wrapping_add(1));
        self.again.borrow_mut().reset();
    }

    fn current_clear_plan(&self) -> Option<ClearPlan> {
        self.cached_clear_plan.borrow().clone()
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
        self.flush_pending_invoke(false);
        let w = Rc::downgrade(self);
        self.drawer.open(anchor, move |opening| {
            if let Some(b) = w.upgrade() {
                if opening == Opening::Fresh {
                    // A fresh open starts at the top.
                    b.disarm_clear();
                    b.selected.set(None);
                    b.scroll.vadjustment().set_value(0.0);
                    b.rows_shown.set(PAGE);
                    b.rendered.borrow_mut().clear();
                }
                b.render();
            }
        });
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
        self.rows_shown.set(PAGE);
        self.scroll.vadjustment().set_value(0.0);
        self.render();
    }

    fn search_active(&self) -> bool {
        self.search.has_focus() || !self.search.text().is_empty()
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
        // The daemon says when a change is on disk; what was read before that
        // may miss it.
        let rev = self.history_rev.get();
        let days = self.cfg.borrow().history.keep_days;
        let key = format!("{query}\u{1f}{unread}\u{1f}{stamp}\u{1f}{rev}\u{1f}{days}");
        if *self.history_key.borrow() == key || *self.history_wanted.borrow() == key {
            return;
        }
        *self.history_wanted.borrow_mut() = key.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let since = telegraph_core::now_ms().saturating_sub(days as u64 * 86_400_000);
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
        let view = self.view.get();
        if view == View::History {
            self.want_history();
        }
        let snap_guard = self.snap.borrow();
        let Some(s) = snap_guard.as_ref() else {
            self.header.set_sub("waiting for the daemon");
            return;
        };
        self.render_header(s);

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

        let query = self.query.borrow();
        let terms = query_terms(&query);
        let hist_guard = (view == View::History).then(|| self.history.borrow());
        let source: Vec<&Note> = match &hist_guard {
            Some(h) => with_live(h, &s.notes),
            None => s.notes.iter().collect(),
        };
        let base: Vec<&Note> = source
            .into_iter()
            .filter(|n| (view != View::Waiting || waiting(n)) && matches_terms(n, &terms))
            .collect();

        self.render_chips(&base);
        let app = self.app.borrow();
        let filtered: Vec<&Note> = match app.as_deref() {
            Some(a) => base.iter().copied().filter(|n| n.app_name() == a).collect(),
            None => base.clone(),
        };
        let grouped = view_groups_refs(view, &filtered);
        let shown: Vec<&Note> = grouped
            .iter()
            .flat_map(|(_, list, _)| list.iter().copied())
            .collect();
        let plan = clear_plan(view, s, &shown, app.as_deref(), &query);
        *self.cached_clear_plan.borrow_mut() = plan.clone();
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
        let limit = self.rows_shown.get();
        // Unread ones past what a snapshot carries.
        let beyond = match view {
            View::Unread => (s.unread as usize).saturating_sub(s.notes.len()),
            _ => 0,
        };
        let mut sig = format!("{view:?}|{:?}|{limit}|{beyond}|", app.as_deref());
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
            (n, _) if beyond > 0 => format!("{n} of {} notifications", s.unread),
            (n, 1) => format!("{n} notifications"),
            (n, a) => format!("{n} notifications from {a} apps"),
        });
        let image_appeared = self
            .tiles
            .borrow()
            .iter()
            .any(|t| t.missing_image && !card::image_missing(&t.built));
        if image_appeared || *self.rendered.borrow() != sig {
            *self.rendered.borrow_mut() = sig;
            self.build_list(&grouped, shown.len(), limit, beyond, query.is_empty());
        }
        // The selection stays on its notification, or clears if no longer visible.
        if let Some(id) = self.selected.get()
            && !self.tiles.borrow().iter().any(|t| t.id == id)
        {
            self.selected.set(None);
        }
        self.mark_selected();
    }

    fn render_header(&self, s: &Snapshot) {
        self.header.lamp.set_text(if s.dnd {
            BELL_OFF
        } else if s.sharing {
            BELL_SLEEP
        } else {
            BELL
        });
        let (status, chip) = match s.level {
            Level::Red => (Status::Stop, "needs you"),
            Level::Amber => (Status::Caution, "waiting"),
            Level::Frost => (Status::Frost, "unread"),
            Level::Quiet => (Status::Idle, "quiet"),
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
            sub.push_str(" \u{b7} do not disturb");
        }
        if s.sharing {
            sub.push_str(&format!(" \u{b7} {SHARE_QUIET}"));
        }
        self.header.set_sub(&sub);
    }

    /// A chip per app in the view, with its count, and All. Reuses existing
    /// buttons when the `(app, count)` list has not changed.
    fn render_chips(self: &Rc<Self>, base: &[&Note]) {
        let apps: Vec<(String, usize)> = groups_refs(base)
            .into_iter()
            .map(|(app, list)| (app, list.len()))
            .collect();
        {
            let mut picked = self.app.borrow_mut();
            if picked
                .as_deref()
                .is_some_and(|p| !apps.iter().any(|(a, _)| a == p))
            {
                *picked = None;
            }
        }
        let picked = self.app.borrow().clone();
        if apps.len() < 2 {
            if !self.chip_buttons.borrow().is_empty() {
                self.chips.clear();
                self.chip_buttons.borrow_mut().clear();
            }
            self.chips.set_visible(false);
            return;
        }
        let desired: Vec<(Option<String>, usize)> = std::iter::once((None, base.len()))
            .chain(apps.into_iter().map(|(a, n)| (Some(a), n)))
            .collect();
        {
            let existing = self.chip_buttons.borrow();
            let same = existing.len() == desired.len()
                && existing
                    .iter()
                    .zip(&desired)
                    .all(|(c, (a, n))| &c.app == a && c.count == *n);
            if same {
                for c in existing.iter() {
                    set_class(&c.button, "active", c.app == picked);
                }
                self.chips.set_visible(true);
                return;
            }
        }
        self.chips.clear();
        let mut buttons = Vec::with_capacity(desired.len());
        self.chips.set_visible(true);
        for (app, count) in desired {
            let text = match &app {
                None => format!("All {count}"),
                Some(a) => format!("{a} {count}"),
            };
            let b = gtk::Button::with_label(&text);
            b.add_css_class("chip");
            b.set_focus_on_click(false);
            set_class(&b, "active", app == picked);
            let w = Rc::downgrade(self);
            let app_for_click = app.clone();
            b.connect_clicked(move |_| {
                if let Some(d) = w.upgrade() {
                    d.disarm_clear();
                    d.rows_shown.set(PAGE);
                    *d.app.borrow_mut() = app_for_click.clone();
                    d.selected.set(None);
                    d.render();
                }
            });
            self.chips.append(&b);
            buttons.push(ChipButton {
                app,
                count,
                button: b,
            });
        }
        *self.chip_buttons.borrow_mut() = buttons;
    }

    fn build_list(
        self: &Rc<Self>,
        grouped: &[(String, Vec<&Note>, bool)],
        total_shown: usize,
        limit: usize,
        beyond: usize,
        query_empty: bool,
    ) {
        // Tiles whose notification did not change stay as they are.
        let mut old: std::collections::HashMap<u32, Tile> =
            self.tiles.take().into_iter().map(|t| (t.id, t)).collect();
        if total_shown == 0 {
            let text = match (self.view.get(), query_empty) {
                (_, false) => "Nothing matches.".to_string(),
                (View::Unread, true) => "Nothing unread. New notifications land here.".into(),
                (View::Waiting, true) => "Nothing waits on you.".into(),
                (View::History, true) => format!(
                    "No notifications in the last {}.",
                    days(self.cfg.borrow().history.keep_days)
                ),
            };
            arrange(&self.list, &[widgets::empty(&text).upcast()]);
            return;
        }
        let history = self.view.get() == View::History;
        let mut rows: Vec<gtk::Widget> = vec![];
        let mut tiles: Vec<Tile> = vec![];
        let now = telegraph_core::now_ms();
        let mut built = 0usize;
        for (app, notes, is_waiting_group) in grouped {
            if built >= limit {
                break;
            }
            let take = notes.len().min(limit - built);
            let slice = &notes[..take];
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
            rows.push(head.upcast());
            for n in slice {
                let tile = match old.remove(&n.id) {
                    Some(t)
                        if t.built == **n
                            && t.history == history
                            && !(t.missing_image && !card::image_missing(n)) =>
                    {
                        t.time.set_text(&when(n, now, history));
                        t
                    }
                    _ => self.tile(n, now, history),
                };
                rows.push(tile.root.clone().upcast());
                tiles.push(tile);
                built += 1;
            }
        }
        let remaining = total_shown.saturating_sub(built);
        if remaining > 0 {
            let more = gtk::Button::with_label(&format!("Load more ({remaining} left)"));
            more.add_css_class("chip");
            more.set_focus_on_click(false);
            more.set_halign(gtk::Align::Center);
            more.set_margin_top(6);
            let w = Rc::downgrade(self);
            more.connect_clicked(move |_| {
                if let Some(b) = w.upgrade() {
                    b.rows_shown.set(b.rows_shown.get().saturating_add(PAGE));
                    b.rendered.borrow_mut().clear();
                    b.render();
                }
            });
            rows.push(more.upcast());
        } else if beyond > 0 {
            rows.push(
                widgets::empty(&format!(
                    "{beyond} older unread are not listed here. History has them."
                ))
                .upcast(),
            );
        }
        arrange(&self.list, &rows);
        *self.tiles.borrow_mut() = tiles;
    }

    fn tile(self: &Rc<Self>, n: &Note, now: u64, history: bool) -> Tile {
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
        let (pic, missing_image) = card::picture_checked(n, 28);
        top.append(&pic);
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
        let time = label(&when(n, now, history), &["sub", "time"]);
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
            if let Some(row) = card::actions(n, move |id, action, token| {
                if let Some(b) = w.upgrade() {
                    b.invoke_and_hide(id, action, token, None);
                }
            }) {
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
        Tile {
            id: n.id,
            built: n.clone(),
            history,
            missing_image,
            time,
            root,
        }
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
        let id = match self.selected.get() {
            Some(id) => id,
            // With nothing picked, Enter takes the first visible tile.
            None => self.tiles.borrow().first()?.id,
        };
        match self.view.get() {
            View::History => {
                let (history, snap) = (self.history.borrow(), self.snap.borrow());
                let open = snap.as_ref().map(|s| s.notes.as_slice()).unwrap_or(&[]);
                with_live(&history, open)
                    .into_iter()
                    .find(|n| n.id == id)
                    .cloned()
            }
            View::Unread | View::Waiting => self
                .snap
                .borrow()
                .as_ref()
                .and_then(|s| s.notes.iter().find(|n| n.id == id).cloned()),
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
        // Past the ones a snapshot carries only the daemon knows, and it says
        // why when it cannot.
        let known = self
            .snap
            .borrow()
            .as_ref()
            .is_none_or(|s| s.unread as usize <= s.notes.len());
        if !n.live && known {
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
        let token = card::activation_token(self.drawer.window());
        self.invoke_and_hide(n.id, "default".into(), token, n.desktop_entry.clone());
    }

    /// Sends any deferred drawer invoke, syncing the Wayland display first when
    /// called after hiding so Hyprland has processed the unmap and released the
    /// exclusive keyboard grab before the app or fallback focuses a window.
    fn flush_pending_invoke(&self, sync_display: bool) {
        let Some(p) = self.pending_invoke.borrow_mut().take() else {
            return;
        };
        if sync_display {
            WidgetExt::display(self.drawer.window()).sync();
        }
        card::invoke(&self.errors, p.id, p.action, p.token, p.focus_desktop_entry);
    }

    /// Holds an invoke captured from the open drawer until the drawer unmaps
    /// (releasing `KeyboardMode::Exclusive` on Hyprland), so neither Hyprland's
    /// exclusive-layer focus refusal nor `refocusLastWindow` overrides focus.
    fn invoke_and_hide(
        self: &Rc<Self>,
        id: u32,
        action: String,
        token: Option<String>,
        focus_desktop_entry: Option<String>,
    ) {
        self.flush_pending_invoke(false);
        *self.pending_invoke.borrow_mut() = Some(PendingInvoke {
            id,
            action,
            token,
            focus_desktop_entry,
        });
        self.hide();
        if !self.drawer.window().is_visible() {
            self.flush_pending_invoke(true);
        }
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
            gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::ISO_Enter
                if press.fresh && !press.yields_enter(self.drawer.window()) =>
            {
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

    #[test]
    fn history_shows_open_ones_as_the_daemon_has_them() {
        let live = note(1, "mail", 10);
        let mut row = live.clone();
        row.live = false;
        let mut ended = note(2, "mail", 5);
        ended.live = false;
        ended.state = State::Dismissed;
        let rows = [row, ended];
        let shown = with_live(&rows, std::slice::from_ref(&live));
        assert!(shown[0].live && !shown[1].live);
        assert!(with_live(&rows, &[]).iter().all(|n| !n.live));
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
        let mixed_refs: Vec<&Note> = mixed.iter().collect();
        let p = clear_plan(View::Unread, &snap, &mixed_refs, None, "").unwrap();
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

        let pw = clear_plan(View::Waiting, &snap, &mixed_refs[..2], None, "").unwrap();
        assert_eq!(
            pw,
            ClearPlan::AllWaiting {
                count: 2,
                ids: vec![1, 2]
            }
        );
        assert!(pw.needs_confirm());
        assert_eq!(pw.button_label(false), "Clear waiting (2)");
        assert_eq!(pw.button_label(true), "Confirm clear (2)?");
        assert_eq!(pw.request(), Request::DismissMany { ids: vec![1, 2] });
        // The same count of other alerts is another question.
        let mut later = snap.clone();
        later.notes[0].id = 9;
        let later = clear_plan(View::Waiting, &later, &[], None, "").unwrap();
        assert_ne!(later.confirm_key(), pw.confirm_key());
        // More than the snapshot has: the daemon knows them all.
        let mut many = snap.clone();
        many.waiting = 300;
        let many = clear_plan(View::Waiting, &many, &[], None, "").unwrap();
        assert_eq!(many.request(), Request::ClearWaiting);

        assert!(clear_plan(View::History, &snap, &mixed_refs, None, "").is_none());

        // Only waiting left on Unread -> switches to Clear waiting.
        let wait_only = mixed[..2].to_vec();
        let wait_refs: Vec<&Note> = wait_only.iter().collect();
        let snap_wait = Snapshot {
            unread: 2,
            needs_you: 1,
            waiting: 2,
            notes: wait_only.clone(),
            ..Default::default()
        };
        let p = clear_plan(View::Unread, &snap_wait, &wait_refs, None, "").unwrap();
        assert_eq!(
            p,
            ClearPlan::AllWaiting {
                count: 2,
                ids: vec![1, 2]
            }
        );

        // Only routine left on Unread.
        let rout_only = mixed[2..].to_vec();
        let rout_refs: Vec<&Note> = rout_only.iter().collect();
        let snap_rout = Snapshot {
            unread: 2,
            notes: rout_only.clone(),
            ..Default::default()
        };
        let p = clear_plan(View::Unread, &snap_rout, &rout_refs, None, "").unwrap();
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
        let chat = [&mixed[1], &mixed[2]];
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
        let mail = [&mixed[3]];
        let p = clear_plan(View::Unread, &snap, &mail, Some("mail"), "").unwrap();
        assert_eq!(p.button_label(false), "Clear shown (1)");
        assert!(!p.needs_confirm());

        // Filtered by waiting-only app ("pager").
        let pager = [&mixed[0]];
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

    #[test]
    fn stylesheet_has_no_hex_colors() {
        assert_eq!(
            bar_anchor::kit::has_hex_color(APP_CSS),
            None,
            "style.css must use only @ba_* tokens"
        );
    }

    #[test]
    #[ignore = "requires an isolated display (xvfb-run / broadway)"]
    fn drawer_audit_fits_width_and_font_floor() {
        if gtk::init().is_err() {
            return;
        }
        let app = gtk::Application::new(None::<&str>, gtk::gio::ApplicationFlags::NON_UNIQUE);
        let _ = app.register(None::<&gtk::gio::Cancellable>);
        let ctx = glib::MainContext::default();
        let pump = |ms: u64| {
            let done = Rc::new(Cell::new(false));
            let d = done.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(ms), move || d.set(true));
            while !done.get() {
                ctx.iteration(true);
            }
        };
        let Some(display) = gdk::Display::default() else {
            return;
        };
        for (scale_name, scale, is_large) in [
            ("default", bar_anchor::config::Scale::Default, false),
            ("large", bar_anchor::config::Scale::Large, true),
        ] {
            let bcfg = bar_anchor::config::Config {
                scale,
                ..bar_anchor::config::Config::default()
            };
            let prov = gtk::CssProvider::new();
            if is_large {
                prov.load_from_string(&bar_anchor::look::base_css_for(&bcfg));
                gtk::style_context_add_provider_for_display(
                    &display,
                    &prov,
                    gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 5,
                );
            }
            let (tx, _rx) = async_channel::unbounded();
            let b = Board::new(&app, tx, false);
            if is_large {
                b.drawer.window().add_css_class("scale-large");
            }
            b.drawer.window().present();
            let base_w = b.cfg.borrow().drawer.width;
            let cap = bcfg.effective_width(base_w).round() as i32;
            let floor = bar_anchor::kit::DEFAULT_FONT_FLOOR_PX * scale.factor();
            for view in View::ALL {
                b.set_view(view);
                pump(40);
                let ctx_name = format!("{scale_name}/{view:?}");
                bar_anchor::kit::assert_width_fit(&b.panel, cap, &ctx_name);
                bar_anchor::kit::assert_font_floor(&b.panel, floor, &ctx_name);
            }
            b.drawer.window().destroy();
            if is_large {
                gtk::style_context_remove_provider_for_display(&display, &prov);
            }
        }
    }
}

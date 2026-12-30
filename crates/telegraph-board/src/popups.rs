//! The popups: one layer-shell window at the screen's top right holding a
//! card per notification on screen.
//!
//! The window draws the daemon's list and nothing else. Each snapshot
//! names the popups; a card not named goes, a card named is built or
//! updated, and the window hides when the list is empty. Nothing here
//! times a popup out or keeps one alive: the daemon does, so a popup can
//! never be left behind by this process (the bug swaync's watchdog was
//! for). When the daemon goes away, every card goes with it.

use crate::card::{self, CLOSE, Errors, describe};
use bar_anchor::config::Scale;
use bar_anchor::widgets::label;
use gtk::glib;
use gtk::prelude::*;
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use telegraph_core::config::Config;
use telegraph_core::model::{Note, Shown};
use telegraph_core::protocol::Request;

struct Card {
    id: u32,
    /// What it was built from, to tell whether a replace changed it.
    built: Note,
    /// `built.image` was absent on disk when the card was built.
    missing_image: bool,
    root: gtk::Box,
}

pub struct Popups {
    window: gtk::Window,
    list: gtk::Box,
    cards: RefCell<Vec<Card>>,
    errors: Errors,
    cfg: RefCell<Config>,
    /// The suite's scale (`lamproom scale`), which widens the popups too.
    scale: Cell<Scale>,
    scale_css: gtk::CssProvider,
    /// Bumped by each [`Popups::cloak`], so only the latest one ends it.
    cloaks: Cell<u64>,
    /// A cloak is running: the window stays hidden whatever the snapshots say.
    cloaked: Cell<bool>,
}

impl Popups {
    /// `layer` false draws into a plain window, for screenshots.
    pub fn new(app: &gtk::Application, cfg: &Config, errors: Errors, layer: bool) -> Rc<Popups> {
        let window = gtk::Window::new();
        window.set_application(Some(app));
        window.set_title(Some("Telegraph"));
        window.set_decorated(false);
        window.set_resizable(false);
        window.add_css_class("popups");
        if layer && gtk4_layer_shell::is_supported() {
            window.init_layer_shell();
            window.set_namespace(Some("telegraph-popups"));
            window.set_layer(Layer::Overlay);
            window.set_keyboard_mode(KeyboardMode::None);
            window.set_anchor(Edge::Top, true);
            window.set_anchor(Edge::Right, true);
        }
        let list = gtk::Box::new(gtk::Orientation::Vertical, 8);
        list.add_css_class("stack");
        window.set_child(Some(&list));
        let scale_css = gtk::CssProvider::new();
        gtk::style_context_add_provider_for_display(
            &gtk::prelude::WidgetExt::display(&window),
            &scale_css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 2,
        );
        let p = Rc::new(Popups {
            window,
            list,
            cards: RefCell::new(vec![]),
            errors,
            cfg: RefCell::new(cfg.clone()),
            scale: Cell::new(Scale::Default),
            scale_css,
            cloaks: Cell::new(0),
            cloaked: Cell::new(false),
        });
        p.set_config(cfg);
        p.set_scale(&bar_anchor::config::Config::load());
        p
    }

    pub fn window(&self) -> &gtk::Window {
        &self.window
    }

    pub fn has_popups(&self) -> bool {
        !self.cards.borrow().is_empty()
    }

    pub fn set_config(&self, cfg: &Config) {
        if self.window.is_layer_window() {
            self.window.set_margin(Edge::Top, cfg.popups.margin_top);
            self.window.set_margin(Edge::Right, cfg.popups.margin_right);
        }
        let changed = *self.cfg.borrow() != *cfg;
        *self.cfg.borrow_mut() = cfg.clone();
        self.size();
        if changed {
            // Sizes and icons come from the config: build every card again.
            let shown: Vec<Note> = self
                .cards
                .borrow()
                .iter()
                .map(|c| c.built.clone())
                .collect();
            self.clear();
            let shown: Vec<Shown> = shown
                .into_iter()
                .map(|note| Shown {
                    note,
                    until: None,
                    held: false,
                })
                .collect();
            self.show(&shown);
        }
    }

    fn size(&self) {
        let width = self.cfg.borrow().popups.width as f64 * self.scale.get().factor();
        self.list.set_width_request(width.round() as i32);
    }

    /// Follows the scale of the suite's drawers. bar-anchor marks only the
    /// drawer's window, so this one gets its classes here, at the same
    /// steps.
    pub fn set_scale(&self, suite: &bar_anchor::config::Config) {
        let factor = suite.scale.factor();
        card::set_class(&self.window, "scale-comfort", factor >= 1.10);
        card::set_class(&self.window, "scale-large", factor >= 1.22);
        self.scale_css.load_from_string(&format!(
            "window.popups {{ font-size: {:.2}px; }}",
            13.0 * factor
        ));
        self.scale.set(suite.scale);
        self.size();
    }

    /// Draws exactly `popups`, newest first.
    pub fn show(&self, popups: &[Shown]) {
        let mut cards = self.cards.borrow_mut();
        // Gone from the list: gone from the screen.
        cards.retain(|c| {
            let keep = popups.iter().any(|p| p.note.id == c.id);
            if !keep {
                self.list.remove(&c.root);
            }
            keep
        });
        let mut prev: Option<gtk::Widget> = None;
        for p in popups {
            let at = cards.iter().position(|c| c.id == p.note.id);
            let root = match at {
                Some(i)
                    if cards[i].built == p.note
                        && !(cards[i].missing_image && !card::image_missing(&p.note)) =>
                {
                    cards[i].root.clone()
                }
                Some(i) => {
                    let (fresh, missing_image) = self.card(&p.note);
                    self.list.insert_child_after(&fresh, Some(&cards[i].root));
                    self.list.remove(&cards[i].root);
                    cards[i] = Card {
                        id: p.note.id,
                        built: p.note.clone(),
                        missing_image,
                        root: fresh.clone(),
                    };
                    fresh
                }
                None => {
                    let (fresh, missing_image) = self.card(&p.note);
                    self.list.append(&fresh);
                    cards.push(Card {
                        id: p.note.id,
                        built: p.note.clone(),
                        missing_image,
                        root: fresh.clone(),
                    });
                    fresh
                }
            };
            self.list.reorder_child_after(&root, prev.as_ref());
            prev = Some(root.upcast());
        }
        cards.sort_by_key(|c| popups.iter().position(|p| p.note.id == c.id));
        let any = !cards.is_empty();
        drop(cards);
        if any && !self.cloaked.get() {
            self.window.set_visible(true);
            // Let the window shrink to the cards left.
            self.window.set_default_size(-1, -1);
        } else {
            self.window.set_visible(false);
        }
    }

    /// Keeps the popups off screen for `ms` milliseconds, for a screenshot
    /// (Lineside's clean capture), then puts back whatever is still open.
    /// A second cloak while one runs extends it.
    pub fn cloak(self: &Rc<Self>, ms: u64) {
        let n = self.cloaks.get() + 1;
        self.cloaks.set(n);
        self.cloaked.set(true);
        self.window.set_visible(false);
        let me = Rc::downgrade(self);
        glib::timeout_add_local_once(std::time::Duration::from_millis(ms), move || {
            let Some(p) = me.upgrade() else { return };
            if p.cloaks.get() != n {
                return;
            }
            p.cloaked.set(false);
            if !p.cards.borrow().is_empty() {
                p.window.set_visible(true);
            }
        });
    }

    /// Takes every card away: the daemon is gone, so nothing says what may
    /// be on screen.
    pub fn clear(&self) {
        for c in self.cards.borrow_mut().drain(..) {
            self.list.remove(&c.root);
        }
        self.window.set_visible(false);
    }

    fn card(&self, n: &Note) -> (gtk::Box, bool) {
        let cfg = self.cfg.borrow();
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.add_css_class("popup");
        if let Some(c) = card::level_class(n.level()) {
            root.add_css_class(c);
        }
        if n.urgency == telegraph_core::model::Urgency::Low {
            root.add_css_class("low");
        }
        root.update_property(&[gtk::accessible::Property::Label(&format!(
            "{}: {}",
            n.app_name(),
            n.summary
        ))]);

        let top = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        let (pic, missing_image) = card::picture_checked(n, cfg.popups.icon_size);
        top.append(&pic);
        let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
        text.set_hexpand(true);
        let head = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let app = card::narrow(label(&n.app_name().to_uppercase(), &["app"]));
        app.set_hexpand(true);
        app.set_ellipsize(gtk::pango::EllipsizeMode::End);
        head.append(&app);
        let close = gtk::Button::with_label(CLOSE);
        close.add_css_class("close");
        close.set_focus_on_click(false);
        describe(&close, "Dismiss");
        {
            let (errors, id) = (self.errors.clone(), n.id);
            close.connect_clicked(move |_| card::send(&errors, Request::Dismiss { id }));
        }
        head.append(&close);
        text.append(&head);
        text.append(&card::summary(n, 2));
        if let Some(b) = card::body(n, 5) {
            text.append(&b);
        }
        top.append(&text);
        root.append(&top);
        if let Some(p) = card::progress(n) {
            root.append(&p);
        }
        let errors = self.errors.clone();
        if let Some(row) = card::actions(n, move |id, action, token| {
            card::invoke(&errors, id, action, token, None);
        }) {
            root.append(&row);
        }

        // A click on the card: its default action, else dismiss. Buttons
        // and links inside take their own clicks first.
        let click = gtk::GestureClick::new();
        click.set_button(gtk::gdk::BUTTON_PRIMARY);
        {
            let (errors, id, invoke_default, desktop_entry) = (
                self.errors.clone(),
                n.id,
                n.live && n.has_default(),
                n.desktop_entry.clone(),
            );
            click.connect_released(move |g, _, _, _| {
                if g.current_event_state()
                    .contains(gtk::gdk::ModifierType::BUTTON1_MASK)
                {
                    if invoke_default {
                        let token = g.widget().as_ref().and_then(card::activation_token);
                        card::invoke(&errors, id, "default".into(), token, desktop_entry.clone());
                    } else {
                        card::send(&errors, Request::Dismiss { id });
                    }
                }
            });
        }
        root.add_controller(click);
        // The middle button dismisses, as in most daemons.
        let middle = gtk::GestureClick::new();
        middle.set_button(gtk::gdk::BUTTON_MIDDLE);
        {
            let (errors, id) = (self.errors.clone(), n.id);
            middle.connect_released(move |_, _, _, _| {
                card::send(&errors, Request::Dismiss { id });
            });
        }
        root.add_controller(middle);
        // While the pointer is on it, its clock stops.
        let motion = gtk::EventControllerMotion::new();
        {
            let (errors, id) = (self.errors.clone(), n.id);
            motion.connect_enter(move |_, _, _| {
                card::send(&errors, Request::Hover { id, on: true });
            });
        }
        {
            let (errors, id) = (self.errors.clone(), n.id);
            motion.connect_leave(move |_| {
                card::send(&errors, Request::Hover { id, on: false });
            });
        }
        root.add_controller(motion);
        root.set_cursor_from_name(Some("pointer"));
        (root, missing_image)
    }

    /// Screenshot mode: saves the popups to `out` once drawn, then quits.
    pub fn shoot(&self, out: std::path::PathBuf, app: gtk::Application) {
        card::capture(self.list.clone().upcast(), out, app);
    }
}

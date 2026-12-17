//! What the popups and the drawer share: a notification's picture, its
//! text, its action buttons, and sending what you did to the daemon.

use bar_anchor::widgets::{label, wrapped};
use gtk::prelude::*;
use telegraph_core::model::{Level, Note};
use telegraph_core::protocol::Request;

pub const BELL: &str = "\u{f009a}";
pub const BELL_OFF: &str = "\u{f009b}";
pub const CLOSE: &str = "\u{f0156}";

/// Something the board tells its owner from another thread.
pub type Errors = async_channel::Sender<String>;

/// Sends a request off the GTK thread; its error, if any, goes to `errors`
/// so a button that cannot work says why instead of doing nothing.
pub fn send(errors: &Errors, req: Request) {
    let errors = errors.clone();
    std::thread::spawn(move || {
        let error = match telegraph_core::protocol::request(&req) {
            Ok(r) => r.error,
            Err(e) => Some(format!("{e:#}")),
        };
        if let Some(e) = error {
            let _ = errors.send_blocking(e);
        }
    });
}

/// The tooltip, and the name a screen reader reads instead of a glyph.
pub fn describe(w: &impl IsA<gtk::Widget>, tip: &str) {
    w.set_tooltip_text(Some(tip));
    w.upcast_ref::<gtk::Widget>()
        .update_property(&[gtk::accessible::Property::Label(tip)]);
}

/// The class a tile or popup takes for its level: red for one that needs
/// you, amber for one that waits.
pub fn level_class(l: Level) -> Option<&'static str> {
    match l {
        Level::Red => Some("stop"),
        Level::Amber => Some("caution"),
        _ => None,
    }
}

pub fn set_class(w: &impl IsA<gtk::Widget>, class: &str, on: bool) {
    if on {
        w.add_css_class(class);
    } else {
        w.remove_css_class(class);
    }
}

/// The picture for a notification at `size` pixels: its image, else its
/// icon (a file or a theme name), else a bell.
pub fn picture(n: &Note, size: i32) -> gtk::Widget {
    let file = n
        .image
        .as_deref()
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| n.icon_file().filter(|p| p.is_file()));
    if let Some(path) = file {
        let img = gtk::Image::from_file(path);
        img.set_pixel_size(size);
        img.add_css_class("pic");
        img.set_valign(gtk::Align::Start);
        return img.upcast();
    }
    if let Some(name) = n.icon_name()
        && gtk::gdk::Display::default()
            .is_some_and(|d| gtk::IconTheme::for_display(&d).has_icon(name))
    {
        let img = gtk::Image::from_icon_name(name);
        img.set_pixel_size(size);
        img.add_css_class("pic");
        img.set_valign(gtk::Align::Start);
        return img.upcast();
    }
    let l = label(BELL, &["pic", "glyph"]);
    l.set_size_request(size, size);
    l.set_xalign(0.5);
    l.set_valign(gtk::Align::Start);
    l.upcast()
}

/// The body as safe markup; links open in the browser.
pub fn body(n: &Note, lines: i32) -> Option<gtk::Label> {
    if n.body.trim().is_empty() {
        return None;
    }
    let l = narrow(wrapped("", &["body"], Some(lines)));
    l.set_markup(&n.body);
    Some(l)
}

/// The summary line, in bold, without markup.
pub fn summary(n: &Note, lines: i32) -> gtk::Label {
    let text = if n.summary.is_empty() {
        n.app_name()
    } else {
        &n.summary
    };
    narrow(wrapped(text, &["summary"], Some(lines)))
}

/// Keeps a label from asking for its whole text on one line. GTK gives a
/// label that wraps a natural width of its unwrapped text, and the popup
/// window takes its natural width, so without this a popup grows as wide
/// as its longest line and nothing in it ever wraps. With it, the card is
/// as wide as its width request and the label wraps to fit.
pub fn narrow(l: gtk::Label) -> gtk::Label {
    l.set_max_width_chars(1);
    l
}

/// A row of buttons for the actions with labels; `None` when it has none
/// or no longer listens for them.
pub fn actions(n: &Note, errors: &Errors, after: impl Fn() + Clone + 'static) -> Option<gtk::Box> {
    if !n.live || n.buttons().is_empty() {
        return None;
    }
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.add_css_class("actions");
    for a in n.buttons() {
        let b = gtk::Button::with_label(&a.label);
        b.set_focus_on_click(false);
        b.set_hexpand(true);
        let (errors, id, key, after) = (errors.clone(), n.id, a.key.clone(), after.clone());
        b.connect_clicked(move |_| {
            send(
                &errors,
                Request::Invoke {
                    id,
                    action: key.clone(),
                },
            );
            after();
        });
        row.append(&b);
    }
    Some(row)
}

/// A progress bar for the `value` hint.
pub fn progress(n: &Note) -> Option<gtk::ProgressBar> {
    let v = n.progress?;
    let p = gtk::ProgressBar::new();
    p.set_fraction(v as f64 / 100.0);
    p.add_css_class("value");
    p.update_property(&[gtk::accessible::Property::Label(&format!("{v}%"))]);
    Some(p)
}

/// A click on the notification itself: its default action while its app
/// listens, else it is dismissed.
pub fn click(n: &Note) -> Request {
    if n.live && n.has_default() {
        Request::Invoke {
            id: n.id,
            action: "default".into(),
        }
    } else {
        Request::Dismiss { id: n.id }
    }
}

/// Screenshot mode: once `widget` has drawn, saves it to `out` as a PNG
/// and quits. Draws the widget itself, not the window, so it works on a
/// hidden workspace too, where no frames are asked for.
pub fn capture(widget: gtk::Widget, out: std::path::PathBuf, app: gtk::Application) {
    let tries = std::rc::Rc::new(std::cell::Cell::new(0));
    gtk::glib::timeout_add_local(std::time::Duration::from_millis(300), move || {
        let (w, h) = (widget.width(), widget.height());
        let paintable = gtk::WidgetPaintable::new(Some(&widget));
        let snapshot = gtk::Snapshot::new();
        paintable.snapshot(&snapshot, w as f64, h as f64);
        tries.set(tries.get() + 1);
        match (
            snapshot.to_node(),
            widget.native().and_then(|n| n.renderer()),
        ) {
            (Some(node), Some(renderer)) if w > 0 && h > 0 => {
                let tex = renderer.render_texture(&node, None);
                match tex.save_to_png(&out) {
                    Ok(()) => println!("{} {w}x{h}", out.display()),
                    Err(e) => eprintln!("telegraph-board: {e}"),
                }
            }
            _ if tries.get() < 30 => return gtk::glib::ControlFlow::Continue,
            _ => eprintln!("telegraph-board: nothing to draw ({w}x{h})"),
        }
        app.quit();
        gtk::glib::ControlFlow::Break
    });
}

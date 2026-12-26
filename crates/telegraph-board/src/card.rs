//! What the popups and the drawer share: a notification's picture, its
//! text, its action buttons, and sending what you did to the daemon.

use bar_anchor::widgets::{label, wrapped};
use gtk::prelude::*;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, mpsc};
use std::time::SystemTime;
use telegraph_core::model::{Level, Note};
use telegraph_core::protocol::Request;

pub const BELL: &str = "\u{f009a}";
pub const BELL_OFF: &str = "\u{f009b}";
pub const CLOSE: &str = "\u{f0156}";

/// Something the board tells its owner from another thread.
pub type Errors = async_channel::Sender<String>;

/// Maximum number of decoded downscaled textures kept in memory.
const MAX_TEX_CACHE: usize = 64;

type TexKey = (PathBuf, SystemTime, i32);

thread_local! {
    static TEX_CACHE: RefCell<VecDeque<(TexKey, gtk::gdk::Texture)>> = const { RefCell::new(VecDeque::new()) };
}

struct Outgoing {
    req: Request,
    errors: Errors,
    focus_fallback: Option<(String, bool)>,
}

fn sender() -> &'static mpsc::Sender<Outgoing> {
    static TX: OnceLock<mpsc::Sender<Outgoing>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Outgoing>();
        std::thread::Builder::new()
            .name("telegraph-req".into())
            .spawn(move || {
                while let Ok(out) = rx.recv() {
                    let (ok, error) = match telegraph_core::protocol::request(&out.req) {
                        Ok(r) => (r.ok, r.error),
                        Err(e) => (false, Some(format!("{e:#}"))),
                    };
                    if let Some(e) = error {
                        let _ = out.errors.send_blocking(e);
                    }
                    if ok && let Some((desktop_entry, had_token)) = out.focus_fallback {
                        std::thread::spawn(move || {
                            crate::focus::maybe_focus_hypr(&desktop_entry, had_token);
                        });
                    }
                }
            })
            .expect("spawn request worker");
        tx
    })
}

/// Asks the compositor for an `xdg_activation_v1` (or X11 startup) token
/// for the surface that just received a user click or key press.
pub fn activation_token(from: &impl IsA<gtk::Widget>) -> Option<String> {
    from.display()
        .app_launch_context()
        .startup_notify_id(None::<&gtk::gio::AppInfo>, &[])
        .map(|s| s.to_string())
        .filter(|t| !t.is_empty())
}

/// Sends a request on the single FIFO worker thread off the GTK thread; its
/// error, if any, goes to `errors` so a button that cannot work says why
/// instead of doing nothing.
pub fn send(errors: &Errors, req: Request) {
    let _ = sender().send(Outgoing {
        req,
        errors: errors.clone(),
        focus_fallback: None,
    });
}

/// Invokes a notification action with an optional activation token and, for
/// default card clicks, an optional `desktop_entry` for the Hyprland focus
/// fallback.
pub fn invoke(
    errors: &Errors,
    id: u32,
    action: String,
    token: Option<String>,
    focus_desktop_entry: Option<String>,
) {
    let token = token.filter(|t| !t.is_empty());
    let had_token = token.is_some();
    let focus_fallback = focus_desktop_entry
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty())
        .map(|d| (d, had_token));
    let _ = sender().send(Outgoing {
        req: Request::Invoke { id, action, token },
        errors: errors.clone(),
        focus_fallback,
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

fn max_scale_factor() -> i32 {
    gtk::gdk::Display::default()
        .map(|d| {
            let monitors = d.monitors();
            (0..monitors.n_items())
                .filter_map(|i| monitors.item(i))
                .filter_map(|o| o.downcast::<gtk::gdk::Monitor>().ok())
                .map(|m| m.scale_factor())
                .max()
                .unwrap_or(1)
        })
        .unwrap_or(1)
        .max(1)
}

fn load_texture(path: &Path, target: i32) -> Option<gtk::gdk::Texture> {
    let use_scale = match gtk::gdk_pixbuf::Pixbuf::file_info(path) {
        Some((format, w, h)) => {
            format.is_scalable() || w <= 0 || h <= 0 || w > target || h > target
        }
        None => true,
    };
    let pixbuf = if use_scale {
        gtk::gdk_pixbuf::Pixbuf::from_file_at_scale(path, target, target, true).ok()?
    } else {
        gtk::gdk_pixbuf::Pixbuf::from_file(path).ok()?
    };
    Some(gtk::gdk::Texture::for_pixbuf(&pixbuf))
}

fn cached_texture(path: &Path, size: i32) -> Option<gtk::gdk::Texture> {
    let target = (size.saturating_mul(max_scale_factor())).max(1);
    let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    if let Some(t) = mtime {
        let key = (path.to_path_buf(), t, target);
        if let Some(tex) = TEX_CACHE.with(|c| {
            let mut cache = c.borrow_mut();
            let pos = cache.iter().position(|(k, _)| k == &key)?;
            let entry = cache.remove(pos)?;
            let tex = entry.1.clone();
            cache.push_back(entry);
            Some(tex)
        }) {
            return Some(tex);
        }
        let tex = load_texture(path, target)?;
        TEX_CACHE.with(|c| {
            let mut cache = c.borrow_mut();
            if cache.len() >= MAX_TEX_CACHE {
                cache.pop_front();
            }
            cache.push_back((key, tex.clone()));
        });
        return Some(tex);
    }
    load_texture(path, target)
}

/// The picture for a notification at `size` pixels: its image, else its
/// icon (a file or a theme name), else a bell. Also reports whether `n.image`
/// was set but not yet present on disk.
pub fn picture_checked(n: &Note, size: i32) -> (gtk::Widget, bool) {
    let image_path = n.image.as_deref().map(PathBuf::from);
    let image_exists = image_path.as_deref().is_some_and(Path::is_file);
    let missing_image = image_path.is_some() && !image_exists;
    let file = image_path
        .filter(|_| image_exists)
        .or_else(|| n.icon_file().filter(|p| p.is_file()));
    if let Some(path) = file
        && let Some(tex) = cached_texture(&path, size)
    {
        let img = gtk::Image::from_paintable(Some(&tex));
        img.set_pixel_size(size);
        img.add_css_class("pic");
        img.set_valign(gtk::Align::Start);
        return (img.upcast(), missing_image);
    }
    if let Some(name) = n.icon_name()
        && gtk::gdk::Display::default()
            .is_some_and(|d| gtk::IconTheme::for_display(&d).has_icon(name))
    {
        let img = gtk::Image::from_icon_name(name);
        img.set_pixel_size(size);
        img.add_css_class("pic");
        img.set_valign(gtk::Align::Start);
        return (img.upcast(), missing_image);
    }
    let l = label(BELL, &["pic", "glyph"]);
    l.set_size_request(size, size);
    l.set_xalign(0.5);
    l.set_valign(gtk::Align::Start);
    (l.upcast(), missing_image)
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
pub fn actions(
    n: &Note,
    on_action: impl Fn(u32, String, Option<String>) + Clone + 'static,
) -> Option<gtk::Box> {
    if !n.live || n.buttons().is_empty() {
        return None;
    }
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.add_css_class("actions");
    for a in n.buttons() {
        let b = gtk::Button::with_label(&a.label);
        b.set_focus_on_click(false);
        b.set_hexpand(true);
        let (id, key, on_action) = (n.id, a.key.clone(), on_action.clone());
        b.connect_clicked(move |btn| {
            let token = activation_token(btn);
            on_action(id, key.clone(), token);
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

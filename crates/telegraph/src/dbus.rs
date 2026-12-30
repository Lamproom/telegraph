//! `org.freedesktop.Notifications` on the session bus, and Telegraph's own
//! small interface beside it (`DoNotDisturb`, which Tannoy reads the way it
//! reads dunst's `paused`). Everything a method gets is turned into plain
//! data here and handed to the daemon; nothing after this needs a bus.

use crate::daemon::{self, Shared};
use std::collections::HashMap;
use telegraph_core::image::Pixels;
use telegraph_core::model::{Hints, Incoming};
use zbus::{Connection, OwnedVariant, Signature, Variant, interface};

pub const NAME: &str = "org.freedesktop.Notifications";
pub const PATH: &str = "/org/freedesktop/Notifications";
pub const IFACE: &str = "org.freedesktop.Notifications";
/// Telegraph's own interface, on the same path.
pub const TELEGRAPH_IFACE: &str = "io.github.nathanielinman.Telegraph";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

/// What the server can do, for GetCapabilities.
pub const CAPABILITIES: [&str; 6] = [
    "actions",
    "body",
    "body-hyperlinks",
    "body-markup",
    "icon-static",
    "persistence",
];

pub struct Notifications {
    pub d: Shared,
}

#[interface(name = "org.freedesktop.Notifications")]
impl Notifications {
    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedVariant>,
        expire_timeout: i32,
    ) -> u32 {
        let images = telegraph_core::paths::images_dir();
        let hints = parse_hints_with(hints, |px| daemon::queue_image(&self.d, &images, px));
        daemon::notify(
            &self.d,
            Incoming {
                app: app_name,
                replaces: replaces_id,
                icon: app_icon,
                summary,
                body,
                actions,
                hints,
                timeout: expire_timeout,
            },
        )
    }

    async fn close_notification(&self, id: u32) {
        daemon::close(&self.d, id);
    }

    async fn get_capabilities(&self) -> Vec<String> {
        CAPABILITIES.iter().map(|c| c.to_string()).collect()
    }

    #[zbus(out_args("name", "vendor", "version", "spec_version"))]
    async fn get_server_information(&self) -> (String, String, String, String) {
        (
            "Telegraph".into(),
            "Lamproom".into(),
            env!("CARGO_PKG_VERSION").into(),
            "1.2".into(),
        )
    }
}

pub struct Control {
    pub d: Shared,
}

#[interface(name = "io.github.nathanielinman.Telegraph")]
impl Control {
    /// Do not disturb. Changes are announced with PropertiesChanged.
    #[zbus(property(emits_changed_signal = "true"))]
    async fn do_not_disturb(&self) -> bool {
        self.d.lock().desk.dnd()
    }

    /// zbus announces a change made here itself.
    #[zbus(property)]
    async fn set_do_not_disturb(&self, on: bool) {
        daemon::set_dnd(&self.d, Some(on), false);
    }
}

/// A signal the daemon sends, in the order it happened.
#[derive(Debug, Clone, PartialEq)]
pub enum Signal {
    Closed { id: u32, reason: u32 },
    ActivationToken { id: u32, token: String },
    Invoked { id: u32, key: String },
    Dnd(bool),
}

/// Sends each signal on `conn`, one at a time and in order, so an app hears
/// ActivationToken before ActionInvoked, and ActionInvoked before the
/// NotificationClosed that follows it.
pub fn emit(conn: &Connection, s: &Signal) -> zbus::Result<()> {
    let none: Option<&str> = None;
    match s {
        Signal::Closed { id, reason } => zbus::block_on(conn.emit_signal(
            none,
            PATH,
            IFACE,
            "NotificationClosed",
            &(*id, *reason),
        )),
        Signal::ActivationToken { id, token } => zbus::block_on(conn.emit_signal(
            none,
            PATH,
            IFACE,
            "ActivationToken",
            &(*id, token.as_str()),
        )),
        Signal::Invoked { id, key } => zbus::block_on(conn.emit_signal(
            none,
            PATH,
            IFACE,
            "ActionInvoked",
            &(*id, key.as_str()),
        )),
        Signal::Dnd(on) => {
            let mut changed: HashMap<&str, Variant> = HashMap::new();
            changed.insert("DoNotDisturb", Variant::Bool(*on));
            let invalidated: Vec<&str> = vec![];
            zbus::block_on(conn.emit_signal(
                none,
                PATH,
                PROPERTIES,
                "PropertiesChanged",
                &(TELEGRAPH_IFACE, changed, invalidated),
            ))
        }
    }
}

/// The hints Telegraph acts on, every hint as JSON for the history, and
/// pixel data saved under `images` as a PNG.
#[cfg(test)]
pub fn parse_hints(hints: &HashMap<String, OwnedVariant>, images: &std::path::Path) -> Hints {
    let hints = hints.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    parse_hints_with(hints, |px| telegraph_core::image::save(images, &px))
}

/// Like [`parse_hints`], handing decoded pixel data to `save_image`.
pub fn parse_hints_with(
    mut hints: HashMap<String, OwnedVariant>,
    mut save_image: impl FnMut(Pixels) -> anyhow::Result<std::path::PathBuf>,
) -> Hints {
    let mut h = Hints::default();
    let mut keys: Vec<&String> = hints.keys().collect();
    keys.sort();
    for k in keys {
        let v: &Variant = &hints[k];
        h.raw.insert(k.clone(), json(v));
        match k.as_str() {
            "urgency" => h.urgency = int(v).map(|u| u.clamp(0, 255) as u8),
            "category" => h.category = string(v),
            "desktop-entry" => h.desktop_entry = string(v),
            "image-path" | "image_path" => h.image_path = string(v),
            "transient" => h.transient = boolean(v),
            "resident" => h.resident = boolean(v),
            "value" => h.value = int(v).map(|x| x.clamp(i32::MIN as i64, i32::MAX as i64) as i32),
            _ => {}
        }
    }
    // The newest name first: an app may send the old ones too.
    for k in ["image-data", "image_data", "icon_data"] {
        let Some(v) = hints.remove(k) else { continue };
        match pixels(v.into()).map(&mut save_image) {
            Some(Ok(path)) => {
                h.image_file = Some(path.to_string_lossy().into_owned());
                break;
            }
            Some(Err(e)) => eprintln!("telegraph: {k}: {e:#}"),
            None => eprintln!("telegraph: {k} is not (iiibiiay)"),
        }
    }
    h
}

fn inner<'a>(v: &'a Variant<'a>) -> &'a Variant<'a> {
    match v {
        Variant::Variant(i) => inner(i),
        v => v,
    }
}

fn int(v: &Variant) -> Option<i64> {
    Some(match inner(v) {
        Variant::U8(x) => *x as i64,
        Variant::I16(x) => *x as i64,
        Variant::U16(x) => *x as i64,
        Variant::I32(x) => *x as i64,
        Variant::U32(x) => *x as i64,
        Variant::I64(x) => *x,
        Variant::U64(x) => (*x).min(i64::MAX as u64) as i64,
        Variant::Bool(b) => *b as i64,
        _ => return None,
    })
}

fn boolean(v: &Variant) -> bool {
    match inner(v) {
        Variant::Bool(b) => *b,
        other => int(other).is_some_and(|i| i != 0),
    }
}

fn string(v: &Variant) -> Option<String> {
    match inner(v) {
        Variant::Str(s) => Some(s.to_string()),
        Variant::ObjectPath(p) => Some(p.to_string()),
        _ => None,
    }
}

/// The `(iiibiiay)` of an `image-data` hint. The pixels are moved, never
/// looked at as a zbus array: its `inner` makes 64 bytes of each one.
fn pixels(v: Variant) -> Option<Pixels> {
    let s = match v {
        Variant::Variant(i) => return pixels(*i),
        Variant::Structure(s) => s,
        _ => return None,
    };
    let mut f = s.into_fields();
    if f.len() != 7 {
        return None;
    }
    let Some(Variant::Array(data)) = f.pop() else {
        return None;
    };
    let data = Vec::<u8>::try_from(data).ok()?;
    Some(Pixels {
        width: int(&f[0])? as i32,
        height: int(&f[1])? as i32,
        rowstride: int(&f[2])? as i32,
        alpha: boolean(&f[3]),
        bits: int(&f[4])? as i32,
        channels: int(&f[5])? as i32,
        data,
    })
}

/// A hint as JSON. Byte arrays (pixels, sounds) are kept as their length.
pub fn json(v: &Variant) -> serde_json::Value {
    use serde_json::{Value as J, json};
    match v {
        Variant::U8(x) => json!(x),
        Variant::Bool(x) => json!(x),
        Variant::I16(x) => json!(x),
        Variant::U16(x) => json!(x),
        Variant::I32(x) => json!(x),
        Variant::U32(x) => json!(x),
        Variant::I64(x) => json!(x),
        Variant::U64(x) => json!(x),
        Variant::F64(x) => json!(x),
        Variant::Str(s) => json!(s.to_string()),
        Variant::Signature(s) => json!(s.to_string()),
        Variant::ObjectPath(p) => json!(p.to_string()),
        Variant::Variant(i) => json(i),
        Variant::Array(a) => {
            if *a.element_signature() == Signature::U8 {
                json!({ "bytes": a.len() })
            } else {
                J::Array(a.inner().iter().map(json).collect())
            }
        }
        Variant::Dict(d) => J::Object(
            d.iter()
                .map(|(k, v)| {
                    let key = match k {
                        Variant::Str(s) => s.to_string(),
                        other => json(other).to_string(),
                    };
                    (key, json(v))
                })
                .collect(),
        ),
        Variant::Structure(s) => {
            let f = s.fields();
            // image-data: the picture's shape, not its pixels.
            if f.len() == 7 && matches!(f[6], Variant::Array(_)) {
                json!({
                    "width": json(&f[0]),
                    "height": json(&f[1]),
                    "channels": json(&f[5]),
                    "bytes": json(&f[6])["bytes"],
                })
            } else {
                J::Array(f.iter().map(json).collect())
            }
        }
        #[allow(unreachable_patterns)]
        _ => J::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(v: Variant<'static>) -> OwnedVariant {
        OwnedVariant::try_from(v).unwrap()
    }

    #[test]
    fn hints() {
        let dir = std::env::temp_dir().join(format!("telegraph-hints-{}", std::process::id()));
        let mut m = HashMap::new();
        m.insert("urgency".to_string(), owned(Variant::U8(2)));
        m.insert("category".to_string(), owned(Variant::from("im.received")));
        m.insert("desktop-entry".to_string(), owned(Variant::from("slack")));
        m.insert("transient".to_string(), owned(Variant::Bool(true)));
        m.insert("value".to_string(), owned(Variant::I32(140)));
        m.insert("sender-pid".to_string(), owned(Variant::I64(4242)));
        let px: (i32, i32, i32, bool, i32, i32, Vec<u8>) = (1, 1, 4, true, 8, 4, vec![1, 2, 3, 4]);
        m.insert("image-data".to_string(), owned(Variant::from(px)));
        let h = parse_hints(&m, &dir);
        assert_eq!(h.urgency, Some(2));
        assert_eq!(h.category.as_deref(), Some("im.received"));
        assert_eq!(h.desktop_entry.as_deref(), Some("slack"));
        assert!(h.transient);
        assert_eq!(h.value, Some(140));
        let file = h.image_file.unwrap();
        assert!(std::path::Path::new(&file).exists());
        assert_eq!(h.raw["sender-pid"], 4242);
        assert_eq!(h.raw["image-data"]["bytes"], 4);
        assert_eq!(h.raw["image-data"]["width"], 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

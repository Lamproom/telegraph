//! Notifications as Telegraph keeps them, and what the drawer and the bar
//! see of the daemon's state.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// The `urgency` hint.
#[derive(
    Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash, Default,
)]
#[serde(rename_all = "lowercase")]
pub enum Urgency {
    Low,
    #[default]
    Normal,
    Critical,
}

impl Urgency {
    /// The hint's byte; anything past 2 is critical, a missing hint normal.
    pub fn from_byte(b: u8) -> Urgency {
        match b {
            0 => Urgency::Low,
            1 => Urgency::Normal,
            _ => Urgency::Critical,
        }
    }

    pub fn as_byte(self) -> u8 {
        self as u8
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Urgency::Low => "low",
            Urgency::Normal => "normal",
            Urgency::Critical => "critical",
        }
    }
}

/// The lamp's color: the most urgent unread notification's.
///
/// - `Quiet`: nothing unread.
/// - `Frost`: unread, routine.
/// - `Amber`: one waits on you: it asked never to expire, or it stays after
///   an action (resident), and it still has actions to take.
/// - `Red`: one needs you now (urgency critical). Nothing else is red.
#[derive(
    Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash, Default,
)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    #[default]
    Quiet,
    Frost,
    Amber,
    Red,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Quiet => "quiet",
            Level::Frost => "frost",
            Level::Amber => "amber",
            Level::Red => "red",
        }
    }
}

/// Where a notification is in its life. Only `Unread` ones are open: on
/// the lamp, in the drawer's first view, able to pop up. The rest are
/// history.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "lowercase")]
pub enum State {
    #[default]
    Unread,
    /// You closed it (x, a click on a popup without an action, clear all).
    Dismissed,
    /// You took one of its actions.
    Acted,
    /// Its app closed it (CloseNotification).
    Closed,
    /// A transient one whose popup ran out; it never reached history.
    Expired,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Unread => "unread",
            State::Dismissed => "dismissed",
            State::Acted => "acted",
            State::Closed => "closed",
            State::Expired => "expired",
        }
    }

    pub fn parse(s: &str) -> State {
        match s {
            "dismissed" => State::Dismissed,
            "acted" => State::Acted,
            "closed" => State::Closed,
            "expired" => State::Expired,
            _ => State::Unread,
        }
    }
}

/// One of a notification's actions: the key goes back to the app, the
/// label is what the button says. The key `default` is a click on the
/// notification itself and has no button.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Action {
    pub key: String,
    pub label: String,
}

/// The `actions` argument of Notify: key, label, key, label. An odd one out
/// at the end has no label and is dropped.
pub fn actions(flat: &[String]) -> Vec<Action> {
    flat.as_chunks::<2>()
        .0
        .iter()
        .map(|[key, label]| Action {
            key: key.clone(),
            label: label.clone(),
        })
        .filter(|a| !a.key.is_empty())
        .collect()
}

/// The file an icon or `image-path` names: an absolute path or a `file://`
/// URI, whose `%20`s are read. `None` for an icon name.
pub fn file_path(s: &str) -> Option<PathBuf> {
    let s = s.trim();
    let Some(uri) = s.strip_prefix("file://") else {
        return s.starts_with('/').then(|| s.into());
    };
    // file://host/path: only this machine's files.
    let path = uri.strip_prefix("localhost").unwrap_or(uri);
    if !path.starts_with('/') {
        return None;
    }
    let mut out = Vec::with_capacity(path.len());
    let mut rest = path.as_bytes();
    while let Some((&b, tail)) = rest.split_first() {
        let hex = |i: usize| (*tail.get(i)? as char).to_digit(16);
        match (b, hex(0), hex(1)) {
            (b'%', Some(hi), Some(lo)) => {
                out.push((hi * 16 + lo) as u8);
                rest = &tail[2..];
            }
            _ => {
                out.push(b);
                rest = tail;
            }
        }
    }
    String::from_utf8(out).ok().map(PathBuf::from)
}

/// A notification.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Note {
    /// The id the app got back from Notify, unique across restarts.
    pub id: u32,
    /// `app_name` as sent.
    pub app: String,
    pub summary: String,
    /// Safe Pango markup ([`crate::markup::sanitize`]).
    pub body: String,
    /// `app_icon` as sent: an icon name, a path or a `file://` URI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// A picture: a file's path (`image-path`, or `image-data` kept as
    /// PNG), or the icon name an app sent as `image-path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<Action>,
    pub urgency: Urgency,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_entry: Option<String>,
    /// `expire_timeout` as sent: -1 the server's default, 0 never, else ms.
    pub timeout: i32,
    #[serde(default)]
    pub resident: bool,
    #[serde(default)]
    pub transient: bool,
    /// The `value` hint, 0 to 100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<u8>,
    /// When it first arrived and when it last changed, in Unix ms.
    pub at: u64,
    pub updated: u64,
    pub state: State,
    /// Its app can still hear about it: it arrived while this daemon ran.
    /// A notification from before a restart keeps its text but not its
    /// actions.
    #[serde(default)]
    pub live: bool,
}

impl Note {
    /// The lamp color it asks for while unread.
    pub fn level(&self) -> Level {
        if self.urgency == Urgency::Critical {
            Level::Red
        } else if self.waits() {
            Level::Amber
        } else {
            Level::Frost
        }
    }

    /// Needs you or waits on an answer (red or amber).
    pub fn is_waiting(&self) -> bool {
        self.level() >= Level::Amber
    }

    /// It waits on you: it asked to stay until you answer (never expire, or
    /// resident) and has something to answer with.
    pub fn waits(&self) -> bool {
        self.live && (self.timeout == 0 || self.resident) && !self.buttons().is_empty()
    }

    /// The actions that get a button: all but `default`.
    pub fn buttons(&self) -> Vec<&Action> {
        self.actions.iter().filter(|a| a.key != "default").collect()
    }

    pub fn has_default(&self) -> bool {
        self.actions.iter().any(|a| a.key == "default")
    }

    pub fn has_action(&self, key: &str) -> bool {
        self.actions.iter().any(|a| a.key == key)
    }

    /// The body without markup.
    pub fn text(&self) -> String {
        crate::markup::plain(&self.body)
    }

    /// The name to show for its app: `app_name`, else the desktop entry,
    /// else "Unknown".
    pub fn app_name(&self) -> &str {
        if !self.app.trim().is_empty() {
            self.app.trim()
        } else if let Some(d) = self.desktop_entry.as_deref().filter(|d| !d.is_empty()) {
            d
        } else {
            "Unknown"
        }
    }

    /// The icon as a file, when it names one.
    pub fn icon_file(&self) -> Option<PathBuf> {
        file_path(self.icon.as_deref()?)
    }

    /// The picture as a file; `None` when `image` is an icon name.
    pub fn image_file(&self) -> Option<PathBuf> {
        file_path(self.image.as_deref()?)
    }

    /// The theme icon names it goes by, best first: `image-path` when that
    /// is a name (libnotify sends `notify-send -i` there), `app_icon`, then
    /// the desktop entry.
    pub fn icon_names(&self) -> impl Iterator<Item = &str> {
        [&self.image, &self.icon, &self.desktop_entry]
            .into_iter()
            .filter_map(|i| i.as_deref())
            .map(str::trim)
            .filter(|i| !i.is_empty() && !i.contains('/'))
    }
}

/// The hints Telegraph acts on. Every hint, these included, is kept in the
/// history as sent (`raw`), apart from pixel data.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Hints {
    pub urgency: Option<u8>,
    pub category: Option<String>,
    pub desktop_entry: Option<String>,
    /// `image-path` (or the older `image_path`).
    pub image_path: Option<String>,
    /// `image-data` saved as a file, by the daemon.
    pub image_file: Option<String>,
    pub transient: bool,
    pub resident: bool,
    pub value: Option<i32>,
    /// Every hint as JSON, for the history.
    pub raw: serde_json::Map<String, serde_json::Value>,
}

/// A Notify call, as the desk takes it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Incoming {
    pub app: String,
    pub replaces: u32,
    pub icon: String,
    pub summary: String,
    /// As sent; the desk sanitizes it.
    pub body: String,
    /// Key, label, key, label.
    pub actions: Vec<String>,
    pub hints: Hints,
    pub timeout: i32,
}

/// A popup on screen.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Shown {
    pub note: Note,
    /// When it leaves the screen, in Unix ms; `None` for one that stays
    /// until you answer it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<u64>,
    /// The pointer is on it: its clock is stopped.
    #[serde(default)]
    pub held: bool,
}

/// What the drawer and the popups draw.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Snapshot {
    pub dnd: bool,
    /// Popups are held because the screen is shared (`[share] quiet`).
    #[serde(default)]
    pub sharing: bool,
    pub level: Level,
    /// Open notifications, and of those the critical ones and the ones that
    /// wait on you (critical + waiting).
    pub unread: u32,
    pub needs_you: u32,
    #[serde(default)]
    pub waiting: u32,
    /// Popups, top first.
    pub popups: Vec<Shown>,
    /// Open notifications, newest first; the most recent
    /// [`SNAPSHOT_NOTES`] of them.
    pub notes: Vec<Note>,
    /// What keeps the daemon from doing its whole job (a history it cannot
    /// write, screen shares it cannot see), each as a sentence for the
    /// drawer and the lamp's tooltip.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<String>,
}

impl Snapshot {
    /// Adds the daemon's own troubles to what the desk says.
    pub fn with_problems(mut self, problems: impl IntoIterator<Item = String>) -> Snapshot {
        self.problems.extend(problems);
        self
    }
}

/// How many open notifications a snapshot carries. The drawer says so when
/// there are more.
pub const SNAPSHOT_NOTES: usize = 200;

#[cfg(test)]
mod tests {
    use super::*;

    fn note() -> Note {
        Note {
            id: 1,
            app: "Slack".into(),
            summary: "s".into(),
            body: String::new(),
            icon: None,
            image: None,
            actions: vec![],
            urgency: Urgency::Normal,
            category: None,
            desktop_entry: None,
            timeout: -1,
            resident: false,
            transient: false,
            progress: None,
            at: 0,
            updated: 0,
            state: State::Unread,
            live: true,
        }
    }

    #[test]
    fn levels() {
        let n = note();
        assert_eq!(n.level(), Level::Frost);
        assert!(!n.is_waiting());
        let low = Note {
            urgency: Urgency::Low,
            ..note()
        };
        assert_eq!(low.level(), Level::Frost);
        assert!(!low.is_waiting());
        let crit = Note {
            urgency: Urgency::Critical,
            ..note()
        };
        assert_eq!(crit.level(), Level::Red);
        assert!(crit.is_waiting());
        let asks = Note {
            timeout: 0,
            actions: actions(&["allow".into(), "Allow".into()]),
            ..note()
        };
        assert_eq!(asks.level(), Level::Amber);
        assert!(asks.is_waiting());
        // Nothing to answer with, or nobody listening: routine.
        let sticky = Note {
            timeout: 0,
            ..note()
        };
        assert_eq!(sticky.level(), Level::Frost);
        assert!(!sticky.is_waiting());
        let gone = Note {
            live: false,
            ..asks.clone()
        };
        assert_eq!(gone.level(), Level::Frost);
        assert!(!gone.is_waiting());
        assert!(Level::Red > Level::Amber && Level::Amber > Level::Frost);
    }

    #[test]
    fn action_pairs() {
        let a = actions(&[
            "default".into(),
            "".into(),
            "join".into(),
            "Join".into(),
            "odd".into(),
        ]);
        assert_eq!(a.len(), 2);
        let n = Note {
            actions: a,
            ..note()
        };
        assert!(n.has_default());
        assert_eq!(n.buttons().len(), 1);
    }

    #[test]
    fn icons() {
        let n = Note {
            icon: Some("file:///usr/share/x.png".into()),
            desktop_entry: Some("slack".into()),
            ..note()
        };
        assert_eq!(n.icon_file(), Some("/usr/share/x.png".into()));
        assert_eq!(n.icon_names().collect::<Vec<_>>(), ["slack"]);
        let n = Note {
            icon: Some("dialog-information".into()),
            ..note()
        };
        assert_eq!(n.icon_names().collect::<Vec<_>>(), ["dialog-information"]);
        assert_eq!(n.icon_file(), None);
        // `notify-send -i dialog-warning` arrives as an image-path.
        let n = Note {
            image: Some("dialog-warning".into()),
            desktop_entry: Some("slack".into()),
            ..note()
        };
        assert_eq!(n.image_file(), None);
        assert_eq!(
            n.icon_names().collect::<Vec<_>>(),
            ["dialog-warning", "slack"]
        );
        for (uri, path) in [
            ("file:///tmp/a%20b.png", Some("/tmp/a b.png")),
            ("file://localhost/tmp/%C3%A9", Some("/tmp/é")),
            ("file:///tmp/100%", Some("/tmp/100%")),
            ("/tmp/a%20b.png", Some("/tmp/a%20b.png")),
            ("file://elsewhere/x.png", None),
        ] {
            assert_eq!(file_path(uri), path.map(PathBuf::from), "{uri}");
        }
    }

    #[test]
    fn urgency_bytes() {
        assert_eq!(Urgency::from_byte(0), Urgency::Low);
        assert_eq!(Urgency::from_byte(2), Urgency::Critical);
        assert_eq!(Urgency::from_byte(9), Urgency::Critical);
        assert_eq!(Urgency::Critical.as_byte(), 2);
    }
}

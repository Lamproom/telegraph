//! The daemon socket: newline-delimited JSON, one request per line, the
//! same shapes as the other Lamproom daemons (`{"cmd":"toggle","anchor":
//! {...}}`, `{"event":"show",...}`).

use crate::Anchor;
use crate::model::{Shown, Snapshot};
use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::time::Duration;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SubKind {
    /// Snapshots and show/hide events, for the drawer and the popups.
    Board,
    /// Waybar JSON lines, already formatted.
    Bar,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Ping,
    Snapshot,
    Subscribe {
        kind: SubKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<String>,
    },
    Toggle {
        #[serde(default)]
        anchor: Option<Anchor>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<Session>,
    },
    Show {
        #[serde(default)]
        anchor: Option<Anchor>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<Session>,
    },
    Hide,
    /// You closed a notification (a popup's x, the drawer's `x`).
    Dismiss {
        id: u32,
    },
    /// You closed several notifications at once (a group or filtered clear).
    DismissMany {
        ids: Vec<u32>,
    },
    /// You took one of its actions (`default` is a click on it).
    Invoke {
        id: u32,
        action: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token: Option<String>,
    },
    /// The pointer entered or left a popup.
    Hover {
        id: u32,
        on: bool,
    },
    /// Dismisses every open notification.
    ClearAll,
    /// Dismisses open routine notifications, leaving critical and waiting ones.
    ClearRoutine,
    /// Dismisses open critical and waiting notifications, leaving routine ones.
    ClearWaiting,
    /// Turns do not disturb on or off; `null` flips it.
    Dnd {
        #[serde(default)]
        on: Option<bool>,
    },
    /// Hides the popups for `ms` milliseconds (at most [`MAX_CAPTURE_MS`]),
    /// so a screenshot (Lineside's clean capture) leaves them out. The reply
    /// comes once the drawer has been told.
    HideForCapture {
        #[serde(default = "capture_ms")]
        ms: u64,
    },
    /// Stops the daemon, for `telegraph restart`.
    Quit,
}

/// The longest a `hide_for_capture` may keep popups away.
pub const MAX_CAPTURE_MS: u64 = 2000;

fn capture_ms() -> u64 {
    400
}

/// The desktop session a click came from, for starting the drawer in it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct Session {
    pub wayland_display: Option<String>,
    pub hyprland: Option<String>,
    pub sway: Option<String>,
    pub niri: Option<String>,
    #[serde(default)]
    pub roadbed: Option<String>,
    #[serde(default)]
    pub roadbed_shell: Option<String>,
}

impl Session {
    const VARS: [&'static str; 6] = [
        "WAYLAND_DISPLAY",
        "HYPRLAND_INSTANCE_SIGNATURE",
        "SWAYSOCK",
        "NIRI_SOCKET",
        "ROADBED_SOCKET",
        "ROADBED_SHELL_SOCKET",
    ];

    /// This process's session, or `None` outside a Wayland one.
    pub fn current() -> Option<Session> {
        let [w, h, s, n, r, rs] =
            Self::VARS.map(|v| std::env::var(v).ok().filter(|v| !v.is_empty()));
        w.is_some().then_some(Session {
            wayland_display: w,
            hyprland: h,
            sway: s,
            niri: n,
            roadbed: r,
            roadbed_shell: rs,
        })
    }

    /// The session systemd's user manager knows, from the output of
    /// `systemctl --user show-environment`. A compositor puts its variables
    /// there once it is up, which can be after the bus started this daemon.
    pub fn parse_environment(text: &str) -> Option<Session> {
        let [w, h, s, n, r, rs] = Self::VARS.map(|v| {
            text.lines()
                .find_map(|l| l.strip_prefix(v)?.strip_prefix('='))
                .filter(|v| !v.is_empty())
                .map(String::from)
        });
        w.is_some().then_some(Session {
            wayland_display: w,
            hyprland: h,
            sway: s,
            niri: n,
            roadbed: r,
            roadbed_shell: rs,
        })
    }

    /// The variables to set (or, with `None`, unset) to run something in it.
    pub fn vars(&self) -> [(&'static str, Option<&str>); 6] {
        let values = [
            self.wayland_display.as_deref(),
            self.hyprland.as_deref(),
            self.sway.as_deref(),
            self.niri.as_deref(),
            self.roadbed.as_deref(),
            self.roadbed_shell.as_deref(),
        ];
        std::array::from_fn(|i| (Self::VARS[i], values[i]))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Reply {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Box<Snapshot>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Do not disturb after a `dnd` request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dnd: Option<bool>,
    /// In a `hide_for_capture` reply: whether anything was on screen to hide.
    /// Lineside waits for the screen to change only when it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<bool>,
    /// In a `snapshot` reply: what the daemon knows of screen shares, for
    /// `telegraph doctor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub share: Option<Box<ShareHealth>>,
    /// In a `ping` reply: the daemon's binary was replaced by an upgrade.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
    /// In a `ping` reply: the daemon's process, to tell whether systemd
    /// runs it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// In a `ping` reply: why the last try to start the popups and the
    /// drawer failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_error: Option<String>,
    /// In a `ping` reply: what is wrong with the history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_error: Option<String>,
}

/// Who shares the screen, and whether the daemon can tell.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct ShareHealth {
    /// `[share] quiet` is on. Off, nothing is watched and the rest is empty.
    pub enabled: bool,
    /// PipeWire answers. Without it most shares go unseen.
    pub pipewire: bool,
    /// Why it does not. `None` with `pipewire` false: not heard from yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// What the compositor's own signal is, or why there is none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compositor: Option<String>,
    /// Who shares or records the screen now.
    pub sources: Vec<String>,
}

impl ShareHealth {
    pub fn active(&self) -> bool {
        !self.sources.is_empty()
    }
}

impl Reply {
    pub fn ok() -> Reply {
        Reply {
            ok: true,
            ..Default::default()
        }
    }

    pub fn err(e: impl ToString) -> Reply {
        Reply {
            ok: false,
            error: Some(e.to_string()),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Snapshot {
        snapshot: Box<Snapshot>,
    },
    /// Popup-only update: unread notifications and counters did not change.
    Popups {
        popups: Vec<Shown>,
    },
    Show {
        #[serde(default)]
        anchor: Option<Anchor>,
    },
    Toggle {
        #[serde(default)]
        anchor: Option<Anchor>,
    },
    Hide,
    /// The history on disk changed: what was read from it is out of date.
    History,
    /// Keep the popups off screen for `ms` milliseconds, for a screenshot.
    HideForCapture {
        ms: u64,
    },
    /// The daemon is going away for good: the drawer exits too.
    Quit,
}

/// Sends one request and reads one reply, waiting at most `timeout`.
pub fn request_within(req: &Request, timeout: Duration) -> Result<Reply> {
    let path = crate::paths::socket_path();
    exchange(crate::transport::connect_to(&path, Some(timeout))?, req)
}

/// Sends one request and reads one reply, with the friendly error when the
/// daemon is not running.
pub fn request(req: &Request) -> Result<Reply> {
    let s = crate::transport::connect()?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    s.set_write_timeout(Some(Duration::from_secs(5)))?;
    exchange(s, req)
}

fn exchange(mut s: crate::transport::Stream, req: &Request) -> Result<Reply> {
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    s.write_all(line.as_bytes())?;
    let mut reader = BufReader::new(s);
    let mut out = String::new();
    reader.read_line(&mut out).map_err(|e| match e.kind() {
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
            anyhow!("the daemon did not answer")
        }
        _ => e.into(),
    })?;
    serde_json::from_str(&out).map_err(|e| anyhow!("bad reply from daemon: {e}"))
}

/// The request that subscribes, as one line with its newline.
pub fn subscribe_line(kind: SubKind) -> String {
    let mut line = serde_json::to_string(&Request::Subscribe {
        kind,
        version: Some(crate::version()),
    })
    .expect("a request always serializes");
    line.push('\n');
    line
}

/// Subscribes and yields raw lines until the daemon goes away.
pub fn subscribe_raw(kind: SubKind) -> Result<impl Iterator<Item = std::io::Result<String>>> {
    let mut s = crate::transport::connect()?;
    s.write_all(subscribe_line(kind).as_bytes())?;
    Ok(BufReader::new(s).lines())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_from_systemd() {
        let s = Session::parse_environment(
            "HOME=/home/n\nNIRI_SOCKET=/run/user/1000/niri.sock\nWAYLAND_DISPLAY=wayland-1\n",
        )
        .unwrap();
        assert_eq!(s.wayland_display.as_deref(), Some("wayland-1"));
        assert_eq!(s.niri.as_deref(), Some("/run/user/1000/niri.sock"));
        assert_eq!(Session::parse_environment("HOME=/home/n\n"), None);
    }

    #[test]
    fn roadbed_session_env_and_backwards_compat() {
        let s = Session::parse_environment(
            "WAYLAND_DISPLAY=wayland-1\nROADBED_SOCKET=/run/user/1000/roadbed.sock\nROADBED_SHELL_SOCKET=/run/user/1000/roadbed-shell.sock\n",
        )
        .unwrap();
        assert_eq!(s.roadbed.as_deref(), Some("/run/user/1000/roadbed.sock"));
        assert_eq!(
            s.roadbed_shell.as_deref(),
            Some("/run/user/1000/roadbed-shell.sock")
        );
        assert_eq!(
            s.vars(),
            [
                ("WAYLAND_DISPLAY", Some("wayland-1")),
                ("HYPRLAND_INSTANCE_SIGNATURE", None),
                ("SWAYSOCK", None),
                ("NIRI_SOCKET", None),
                ("ROADBED_SOCKET", Some("/run/user/1000/roadbed.sock")),
                (
                    "ROADBED_SHELL_SOCKET",
                    Some("/run/user/1000/roadbed-shell.sock")
                ),
            ]
        );
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<Session>(&json).unwrap(), s);

        let legacy: Session = serde_json::from_str(
            r#"{"wayland_display":"wayland-1","niri":"/run/user/1000/niri.sock"}"#,
        )
        .unwrap();
        assert_eq!(legacy.wayland_display.as_deref(), Some("wayland-1"));
        assert_eq!(legacy.niri.as_deref(), Some("/run/user/1000/niri.sock"));
        assert_eq!(legacy.roadbed, None);
        assert_eq!(legacy.roadbed_shell, None);
        assert_eq!(legacy.vars()[4], ("ROADBED_SOCKET", None));
        assert_eq!(legacy.vars()[5], ("ROADBED_SHELL_SOCKET", None));
    }

    #[test]
    fn request_shapes() {
        let r: Request = serde_json::from_str(r#"{"cmd":"toggle"}"#).unwrap();
        assert_eq!(
            r,
            Request::Toggle {
                anchor: None,
                session: None
            }
        );
        let s = serde_json::to_string(&Request::Invoke {
            id: 4,
            action: "default".into(),
            token: None,
        })
        .unwrap();
        assert_eq!(s, r#"{"cmd":"invoke","id":4,"action":"default"}"#);
        let r: Request = serde_json::from_str(&s).unwrap();
        assert_eq!(
            r,
            Request::Invoke {
                id: 4,
                action: "default".into(),
                token: None,
            }
        );
        let s = serde_json::to_string(&Request::Invoke {
            id: 4,
            action: "default".into(),
            token: Some("tok-123".into()),
        })
        .unwrap();
        assert_eq!(
            s,
            r#"{"cmd":"invoke","id":4,"action":"default","token":"tok-123"}"#
        );
        let r: Request = serde_json::from_str(&s).unwrap();
        assert_eq!(
            r,
            Request::Invoke {
                id: 4,
                action: "default".into(),
                token: Some("tok-123".into()),
            }
        );
        let r: Request = serde_json::from_str(r#"{"cmd":"dnd"}"#).unwrap();
        assert_eq!(r, Request::Dnd { on: None });
        let s = serde_json::to_string(&Request::ClearAll).unwrap();
        assert_eq!(s, r#"{"cmd":"clear_all"}"#);
        let s = serde_json::to_string(&Request::ClearRoutine).unwrap();
        assert_eq!(s, r#"{"cmd":"clear_routine"}"#);
        let r: Request = serde_json::from_str(&s).unwrap();
        assert_eq!(r, Request::ClearRoutine);
        let s = serde_json::to_string(&Request::ClearWaiting).unwrap();
        assert_eq!(s, r#"{"cmd":"clear_waiting"}"#);
        let r: Request = serde_json::from_str(&s).unwrap();
        assert_eq!(r, Request::ClearWaiting);
        let s = serde_json::to_string(&Request::DismissMany { ids: vec![2, 5] }).unwrap();
        assert_eq!(s, r#"{"cmd":"dismiss_many","ids":[2,5]}"#);
        let r: Request = serde_json::from_str(&s).unwrap();
        assert_eq!(r, Request::DismissMany { ids: vec![2, 5] });
        let r: Request = serde_json::from_str(r#"{"cmd":"hide_for_capture","ms":300}"#).unwrap();
        assert_eq!(r, Request::HideForCapture { ms: 300 });
        let r: Request = serde_json::from_str(r#"{"cmd":"hide_for_capture"}"#).unwrap();
        assert_eq!(r, Request::HideForCapture { ms: 400 });
    }

    #[test]
    fn event_shapes() {
        assert_eq!(
            serde_json::to_string(&Event::Hide).unwrap(),
            r#"{"event":"hide"}"#
        );
        assert_eq!(
            serde_json::to_string(&Reply::ok()).unwrap(),
            r#"{"ok":true}"#
        );
        let pop = Event::Popups {
            popups: vec![Shown {
                note: crate::model::Note {
                    id: 7,
                    app: "chat".into(),
                    summary: "ping".into(),
                    body: String::new(),
                    icon: None,
                    image: None,
                    actions: vec![],
                    urgency: crate::model::Urgency::Normal,
                    category: None,
                    desktop_entry: None,
                    timeout: -1,
                    resident: false,
                    transient: true,
                    progress: None,
                    at: 100,
                    updated: 100,
                    state: crate::model::State::Unread,
                    live: true,
                },
                until: Some(5100),
                held: false,
            }],
        };
        let wire = serde_json::to_string(&pop).unwrap();
        assert!(wire.starts_with(r#"{"event":"popups","#), "{wire}");
        let back: Event = serde_json::from_str(&wire).unwrap();
        assert_eq!(back, pop);
    }
}

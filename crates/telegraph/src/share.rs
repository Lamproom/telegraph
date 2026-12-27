//! Watches for screen shares and recordings: PipeWire and Logbook through
//! `bar_anchor::screencast`, and the compositor's own signal for recorders
//! neither of them sees. What it means for popups is the desk's business.

use bar_anchor::hypr::parse_screencast_event;
use bar_anchor::screencast::{self, WatchHandle, WatchUpdate};
use bar_anchor::{ScreencastEvent, ScreencastStatus};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use telegraph_core::protocol::ShareHealth;
use telegraph_core::share::Casts;

enum Msg {
    Screen(WatchUpdate),
    Compositor(Change),
}

enum Change {
    Started(String),
    Stopped(String),
    /// Its connection ended.
    Lost,
    /// What can be seen of it, for the log and `telegraph doctor`.
    Says(String),
}

/// Calls `report` with every change until the handle is dropped.
pub fn watch(report: impl FnMut(ShareHealth) + Send + 'static) -> WatchHandle {
    let (tx, rx) = mpsc::channel();
    let compositor = tx.clone();
    std::thread::spawn(move || {
        follow_compositor(|c| compositor.send(Msg::Compositor(c)).is_ok());
    });
    std::thread::spawn(move || gather(rx, report));
    screencast::watch(move |u| {
        let _ = tx.send(Msg::Screen(u));
    })
}

/// Makes one answer out of all sources.
fn gather(rx: mpsc::Receiver<Msg>, mut report: impl FnMut(ShareHealth)) {
    let start = Instant::now();
    let now = || start.elapsed().as_millis() as u64;
    let mut screen = WatchUpdate::default();
    let mut casts = Casts::default();
    let mut compositor = None;
    let mut last = None;
    loop {
        let msg = match casts.deadline() {
            Some(t) => rx.recv_timeout(Duration::from_millis(t.saturating_sub(now()))),
            None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        match msg {
            Ok(Msg::Screen(u)) => screen = u,
            Ok(Msg::Compositor(Change::Started(kind))) => casts.started(&kind, now()),
            Ok(Msg::Compositor(Change::Stopped(kind))) => casts.stopped(&kind, now()),
            Ok(Msg::Compositor(Change::Lost)) => casts.lost(now()),
            Ok(Msg::Compositor(Change::Says(what))) => compositor = Some(what),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        casts.tick(now());
        let health = health(&screen, casts.sharing(), compositor.clone());
        if last.as_ref() != Some(&health) {
            report(health.clone());
            last = Some(health);
        }
    }
}

fn health(screen: &WatchUpdate, casting: bool, compositor: Option<String>) -> ShareHealth {
    let mut sources = screen.pw_sources.clone();
    if screen.logbook_active {
        sources.push("Logbook".into());
    }
    // PipeWire and Logbook name who it is; this only knows that it happens.
    if casting && sources.is_empty() {
        sources.push("a screen recorder".into());
    }
    ShareHealth {
        enabled: true,
        pipewire: screen.pw_connected,
        error: screen.error.clone(),
        compositor,
        sources,
    }
}

/// The first and the last wait for a compositor that does not answer. After
/// that there is none in this session, and PipeWire has to do.
const FIRST_WAIT: Duration = Duration::from_secs(1);
const LAST_WAIT: Duration = Duration::from_secs(64);

/// Follows the compositor's screencast events until it turns out to have
/// none, or `send` returns false.
fn follow_compositor(send: impl Fn(Change) -> bool) {
    let mut wait = FIRST_WAIT;
    while wait <= LAST_WAIT {
        let followed = match bar_anchor::screencasting() {
            Ok(ScreencastStatus::EventStreamOnly { compositor }) => {
                bar_anchor::hypr::event_socket()
                    .and_then(|p| UnixStream::connect(p).ok())
                    .map(|s| {
                        send(Change::Says(format!("following {compositor}'s events")))
                            && lines(s, |line| hyprland(line, &send))
                    })
            }
            Ok(ScreencastStatus::Active { .. } | ScreencastStatus::Inactive) => {
                bar_anchor::niri::socket()
                    .and_then(|p| UnixStream::connect(p).ok())
                    .and_then(|mut s| s.write_all(b"\"EventStream\"\n").is_ok().then_some(s))
                    .map(|s| {
                        let mut active = false;
                        send(Change::Says("following niri's casts".into()))
                            && lines(s, |line| niri(line, &mut active, &send))
                    })
            }
            Ok(ScreencastStatus::Unsupported { reason, .. }) => {
                send(Change::Says(reason));
                return;
            }
            Err(_) => None,
        };
        match followed {
            Some(false) => return,
            Some(true) => {
                if !send(Change::Lost) || !send(Change::Says("the compositor went away".into())) {
                    return;
                }
                wait = FIRST_WAIT;
            }
            None => wait *= 2,
        }
        std::thread::sleep(wait);
    }
    send(Change::Says("no compositor reports its casts".into()));
}

/// Hands each line on until the stream ends (true) or `f` returns false.
/// Lines carry window titles, which need not be UTF-8.
fn lines(s: UnixStream, mut f: impl FnMut(&str) -> bool) -> bool {
    let mut r = BufReader::new(s);
    let mut line = vec![];
    loop {
        line.clear();
        match r.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return true,
            Ok(_) if !f(&String::from_utf8_lossy(&line)) => return false,
            Ok(_) => {}
        }
    }
}

fn hyprland(line: &str, send: impl Fn(Change) -> bool) -> bool {
    match parse_screencast_event(line) {
        Some(ScreencastEvent::Started { kind }) => send(Change::Started(kind)),
        Some(ScreencastEvent::Stopped { kind }) => send(Change::Stopped(kind)),
        None => true,
    }
}

/// `CastsChanged` (which also opens the stream), `CastStartedOrChanged` and
/// `CastStopped` are when to ask for the casts.
fn niri(line: &str, active: &mut bool, send: impl Fn(Change) -> bool) -> bool {
    if !line.starts_with("{\"Cast") {
        return true;
    }
    let Ok(status) = bar_anchor::screencasting() else {
        return true;
    };
    let now = matches!(status, ScreencastStatus::Active { .. });
    if std::mem::replace(active, now) == now {
        return true;
    }
    let kind = "niri".to_string();
    send(if now {
        Change::Started(kind)
    } else {
        Change::Stopped(kind)
    })
}

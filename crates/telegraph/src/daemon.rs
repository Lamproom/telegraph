//! The daemon: `org.freedesktop.Notifications` on the session bus, the
//! socket the bar, the drawer and the CLI use, and the threads around the
//! desk (`telegraph_core::desk`), which holds every rule.
//!
//! - D-Bus calls and socket requests change the desk under one lock and
//!   hand its effects on: history writes to the store thread, signals to
//!   the signal thread (in order), redraws to the subscribers.
//! - The clock thread sleeps until the next popup is due and ticks the desk.
//! - The drawer process (`telegraph-board`) draws the popups and the
//!   drawer. It is started with the daemon and again when it is needed and
//!   gone.

use crate::dbus::{self, Signal};
use anyhow::{Context, Result, anyhow};
use std::io::{BufRead, BufReader, Write};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use telegraph_core::config::Config;
use telegraph_core::desk::{Desk, Effect, Timing};
use telegraph_core::model::{Incoming, Note};
use telegraph_core::protocol::{Event, Reply, Request, Session, SubKind};
use telegraph_core::store::Store;
use telegraph_core::transport::{Listener, Stream};
use telegraph_core::{now_ms, paths};

pub struct State {
    pub desk: Desk,
    cfg: Config,
    bars: Vec<Sub>,
    boards: Vec<Sub>,
    /// A show the drawer has not received yet because it is still starting.
    pending: Option<Event>,
    board_started: Option<Instant>,
    /// The session the last click came from, to start the drawer in.
    session: Option<Session>,
    last_bar: String,
    next_sub: u64,
}

pub struct Daemon {
    state: Mutex<State>,
    /// Wakes the clock thread when a popup's time changes.
    cv: Condvar,
    signals: mpsc::Sender<Signal>,
    store: mpsc::Sender<StoreOp>,
    /// Starts `telegraph-board`; off in tests (`TELEGRAPH_NO_BOARD=1`).
    board: bool,
}

pub type Shared = Arc<Daemon>;

impl Daemon {
    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

enum StoreOp {
    Put(Box<Note>, Option<serde_json::Value>),
    Prune(u64),
}

fn send_line(s: &mut Stream, line: &str) -> bool {
    s.write_all(line.as_bytes())
        .and_then(|_| s.write_all(b"\n"))
        .and_then(|_| s.flush())
        .is_ok()
}

/// Lines a subscriber may fall behind by before it counts as stuck.
const SUB_QUEUE: usize = 64;

/// A bar or drawer subscription, written by its own thread, so a reader
/// that stops reading never holds up the lock.
struct Sub {
    id: u64,
    tx: mpsc::SyncSender<String>,
}

impl Sub {
    fn new(id: u64, mut s: Stream) -> Sub {
        let (tx, rx) = mpsc::sync_channel::<String>(SUB_QUEUE);
        std::thread::spawn(move || {
            for line in rx {
                if !send_line(&mut s, &line) {
                    break;
                }
            }
            let _ = s.shutdown(std::net::Shutdown::Both);
        });
        Sub { id, tx }
    }

    fn send(&self, line: &str) -> bool {
        self.tx.try_send(line.to_string()).is_ok()
    }
}

fn broadcast(subs: &mut Vec<Sub>, line: &str) -> usize {
    subs.retain(|s| s.send(line));
    subs.len()
}

fn event_line(e: &Event) -> String {
    serde_json::to_string(e).unwrap_or_default()
}

/// Hands the desk's effects on. Call it with the lock held, so effects go
/// out in the order they happened.
fn apply(d: &Shared, st: &mut State, fx: Vec<Effect>) {
    let mut changed = false;
    for e in fx {
        match e {
            Effect::Store { note, hints } => {
                let _ = d.store.send(StoreOp::Put(note, hints));
            }
            Effect::Closed { id, reason } => {
                let _ = d.signals.send(Signal::Closed {
                    id,
                    reason: reason as u32,
                });
            }
            Effect::Invoked { id, key } => {
                let _ = d.signals.send(Signal::Invoked { id, key });
            }
            Effect::Dnd(on) => {
                let _ = d.signals.send(Signal::Dnd(on));
                save_dnd(on);
            }
            Effect::Changed => changed = true,
        }
    }
    if changed {
        refresh(d, st);
    }
    d.cv.notify_all();
}

/// Sends the bar its line (when it changed) and the drawer a snapshot.
fn refresh(d: &Shared, st: &mut State) {
    let snap = st.desk.snapshot();
    let line =
        serde_json::to_string(&telegraph_core::bar::line(&snap, &st.cfg.bar)).unwrap_or_default();
    if line != st.last_bar {
        broadcast(&mut st.bars, &line);
        st.last_bar = line;
    }
    let popups = !snap.popups.is_empty();
    let n = broadcast(
        &mut st.boards,
        &event_line(&Event::Snapshot {
            snapshot: Box::new(snap),
        }),
    );
    if n == 0 && popups {
        start_board(d, st);
    }
}

pub fn notify(d: &Shared, inc: Incoming) -> u32 {
    let mut st = d.lock();
    let (id, fx) = st.desk.notify(inc, now_ms());
    apply(d, &mut st, fx);
    id
}

pub fn close(d: &Shared, id: u32) {
    let mut st = d.lock();
    let fx = st.desk.close(id, now_ms());
    apply(d, &mut st, fx);
}

fn load_dnd() -> bool {
    std::fs::read_to_string(paths::state_file())
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.get("dnd").and_then(|d| d.as_bool()))
        .unwrap_or(false)
}

fn save_dnd(on: bool) {
    let path = paths::state_file();
    if let Some(dir) = path.parent() {
        let _ = paths::private_dir(dir);
    }
    let tmp = path.with_extension("tmp");
    let text = serde_json::json!({ "dnd": on }).to_string();
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Starts `telegraph-board`, preferring the one installed next to
/// `telegraph`, at most every 5 seconds.
fn start_board(d: &Shared, st: &mut State) {
    if !d.board
        || st
            .board_started
            .is_some_and(|t| t.elapsed() < Duration::from_secs(5))
    {
        return;
    }
    st.board_started = Some(Instant::now());
    let local = paths::exe()
        .as_ref()
        .and_then(|e| e.parent())
        .map(|dir| dir.join("telegraph-board"))
        .filter(|p| p.exists());
    let bin = local
        .map(|p| p.into_os_string())
        .unwrap_or_else(|| "telegraph-board".into());
    let mut cmd = std::process::Command::new(&bin);
    cmd.stdin(std::process::Stdio::null());
    for (var, value) in st.session.as_ref().map(Session::vars).into_iter().flatten() {
        match value {
            Some(v) => cmd.env(var, v),
            None => cmd.env_remove(var),
        };
    }
    // A development daemon's drawer leaves the installed ones alone.
    if let Some(dir) = std::env::var_os("TELEGRAPH_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        cmd.env(
            "BAR_ANCHOR_RUNTIME_DIR",
            std::path::PathBuf::from(dir).join("bar-anchor"),
        );
    }
    if let Ok(f) = paths::open_log(&paths::board_log())
        && let Ok(f2) = f.try_clone()
    {
        cmd.stdout(f).stderr(f2);
    }
    match cmd.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => eprintln!("telegraph: cannot start {}: {e}", bin.to_string_lossy()),
    }
}

/// Delivers a show or toggle to the drawer, starting it when none is
/// connected.
fn to_board(d: &Shared, st: &mut State, ev: Event, session: Option<Session>) {
    if session.is_some() {
        st.session = session;
    }
    if broadcast(&mut st.boards, &event_line(&ev)) > 0 {
        return;
    }
    let show = match ev {
        Event::Toggle { anchor } | Event::Show { anchor } => Event::Show { anchor },
        other => other,
    };
    if matches!(show, Event::Hide) {
        return;
    }
    st.pending = Some(show);
    // A click is worth starting it now, however recent the last try.
    st.board_started = None;
    start_board(d, st);
}

fn subscribe(d: &Shared, kind: SubKind, w: Stream) -> Option<u64> {
    let mut st = d.lock();
    st.next_sub += 1;
    let id = st.next_sub;
    let sub = Sub::new(id, w);
    match kind {
        SubKind::Board => {
            let mut ok = sub.send(&event_line(&Event::Snapshot {
                snapshot: Box::new(st.desk.snapshot()),
            }));
            if let Some(p) = st.pending.take() {
                ok &= sub.send(&event_line(&p));
            }
            ok.then(|| st.boards.push(sub))?;
        }
        SubKind::Bar => {
            let line =
                serde_json::to_string(&telegraph_core::bar::line(&st.desk.snapshot(), &st.cfg.bar))
                    .unwrap_or_default();
            sub.send(&line).then(|| st.bars.push(sub))?;
        }
    }
    Some(id)
}

/// A subscriber's connection ended. A drawer that goes takes the pointer
/// with it: popups it held run again, and it comes back when needed.
fn unsubscribe(d: &Shared, id: u64) {
    let mut st = d.lock();
    st.bars.retain(|s| s.id != id);
    let had = st.boards.len();
    st.boards.retain(|s| s.id != id);
    if st.boards.len() < had && st.boards.is_empty() {
        st.desk.release_all(now_ms());
        if !st.desk.snapshot().popups.is_empty() {
            start_board(d, &mut st);
        }
        d.cv.notify_all();
    }
}

fn retire(st: &mut State) -> ! {
    broadcast(&mut st.boards, &event_line(&Event::Quit));
    std::thread::sleep(Duration::from_millis(200));
    std::process::exit(0);
}

fn handle(d: Shared, stream: Stream) {
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut writer = stream;
    let mut lines = BufReader::new(read_half).lines();
    while let Some(Ok(line)) = lines.next() {
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let _ = send_line(
                    &mut writer,
                    &serde_json::to_string(&Reply::err(format!("bad request: {e}")))
                        .unwrap_or_default(),
                );
                continue;
            }
        };
        let reply = match req {
            Request::Ping => Reply {
                version: Some(telegraph_core::version()),
                stale: paths::exe_replaced(),
                ..Reply::ok()
            },
            Request::Quit => {
                let _ = send_line(
                    &mut writer,
                    &serde_json::to_string(&Reply::ok()).unwrap_or_default(),
                );
                retire(&mut d.lock());
            }
            Request::Snapshot => Reply {
                snapshot: Some(Box::new(d.lock().desk.snapshot())),
                ..Reply::ok()
            },
            Request::Subscribe { kind, .. } => {
                let _ = writer.set_write_timeout(Some(Duration::from_secs(2)));
                let Some(id) = subscribe(&d, kind, writer) else {
                    return;
                };
                // It sends nothing more; this is how its end is noticed.
                while let Some(Ok(_)) = lines.next() {}
                unsubscribe(&d, id);
                return;
            }
            Request::Toggle { anchor, session } => {
                let mut st = d.lock();
                to_board(&d, &mut st, Event::Toggle { anchor }, session);
                Reply::ok()
            }
            Request::Show { anchor, session } => {
                let mut st = d.lock();
                to_board(&d, &mut st, Event::Show { anchor }, session);
                Reply::ok()
            }
            Request::Hide => {
                let mut st = d.lock();
                st.pending = None;
                broadcast(&mut st.boards, &event_line(&Event::Hide));
                Reply::ok()
            }
            Request::HideForCapture { ms } => {
                let ms = ms.min(telegraph_core::protocol::MAX_CAPTURE_MS);
                broadcast(
                    &mut d.lock().boards,
                    &event_line(&Event::HideForCapture { ms }),
                );
                Reply::ok()
            }
            Request::Dismiss { id } => {
                let mut st = d.lock();
                let fx = st.desk.dismiss(id, now_ms());
                apply(&d, &mut st, fx);
                Reply::ok()
            }
            Request::DismissMany { ids } => {
                let mut st = d.lock();
                let fx = st.desk.dismiss_many(&ids, now_ms());
                apply(&d, &mut st, fx);
                Reply::ok()
            }
            Request::Invoke { id, action } => {
                let mut st = d.lock();
                match st.desk.invoke(id, &action, now_ms()) {
                    Ok(fx) => {
                        apply(&d, &mut st, fx);
                        Reply::ok()
                    }
                    Err(e) => Reply::err(e),
                }
            }
            Request::Hover { id, on } => {
                let mut st = d.lock();
                st.desk.hover(id, on, now_ms());
                d.cv.notify_all();
                Reply::ok()
            }
            Request::ClearAll => {
                let mut st = d.lock();
                let fx = st.desk.clear_all(now_ms());
                apply(&d, &mut st, fx);
                Reply::ok()
            }
            Request::ClearRoutine => {
                let mut st = d.lock();
                let fx = st.desk.clear_routine(now_ms());
                apply(&d, &mut st, fx);
                Reply::ok()
            }
            Request::ClearWaiting => {
                let mut st = d.lock();
                let fx = st.desk.clear_waiting(now_ms());
                apply(&d, &mut st, fx);
                Reply::ok()
            }
            Request::Dnd { on } => {
                let mut st = d.lock();
                let on = on.unwrap_or(!st.desk.dnd());
                let fx = st.desk.set_dnd(on, now_ms());
                apply(&d, &mut st, fx);
                Reply {
                    dnd: Some(on),
                    ..Reply::ok()
                }
            }
        };
        if !send_line(
            &mut writer,
            &serde_json::to_string(&reply).unwrap_or_default(),
        ) {
            return;
        }
    }
}

/// How often the history is pruned while the daemon runs.
const PRUNE_EVERY: Duration = Duration::from_secs(6 * 3600);

/// Sleeps until the next popup is due (or something changes) and ticks.
fn clock(d: Shared) {
    let mut pruned = Instant::now();
    let mut st = d.lock();
    loop {
        let now = now_ms();
        let fx = st.desk.tick(now);
        if !fx.is_empty() {
            apply(&d, &mut st, fx);
        }
        if pruned.elapsed() >= PRUNE_EVERY {
            pruned = Instant::now();
            let before = now.saturating_sub(st.cfg.history.keep_days as u64 * 86_400_000);
            let _ = d.store.send(StoreOp::Prune(before));
            let fx = st.desk.forget(before);
            apply(&d, &mut st, fx);
        }
        let wait = st
            .desk
            .next_deadline()
            .map(|t| Duration::from_millis(t.saturating_sub(now_ms()).max(1)))
            .unwrap_or(PRUNE_EVERY)
            .min(PRUNE_EVERY);
        st =
            d.cv.wait_timeout(st, wait)
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
    }
}

fn store_thread(store: Store, rx: mpsc::Receiver<StoreOp>, keep_days: u32) {
    for op in rx {
        let r = match op {
            StoreOp::Put(n, hints) => store.put(&n, hints.as_ref()),
            StoreOp::Prune(before) => store.prune(before).map(|_| {
                telegraph_core::image::prune(&paths::images_dir(), keep_days);
            }),
        };
        if let Err(e) = r {
            eprintln!("telegraph: history: {e:#}");
        }
    }
}

/// Exits when the bus goes away or another daemon takes the name: the
/// signal stream ends, or says so.
fn watch_bus(conn: zbus::Connection) {
    use zbus::MatchRule;
    use zbus::message::Type;
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender("org.freedesktop.DBus")
        .member("NameLost")
        .build();
    let stream = match rule {
        Ok(r) => zbus::block_on(zbus::MessageStream::for_match_rule(r, &conn, None)),
        Err(e) => Err(e),
    };
    let mut stream = match stream {
        Ok(s) => s,
        Err(e) => {
            eprintln!("telegraph: cannot watch the bus: {e}");
            return;
        }
    };
    loop {
        let next = zbus::block_on(std::future::poll_fn(|cx| {
            use futures_core::Stream as _;
            std::pin::Pin::new(&mut stream).poll_next(cx)
        }));
        match next {
            None => {
                eprintln!("telegraph: the session bus closed");
                std::process::exit(0);
            }
            Some(Ok(m)) => {
                let name: Option<String> = m.body().deserialize::<String>().ok();
                if name.as_deref() == Some(dbus::NAME) {
                    eprintln!("telegraph: another notification daemon took {}", dbus::NAME);
                    std::process::exit(0);
                }
            }
            Some(Err(_)) => {}
        }
    }
}

/// `telegraph daemon [--replace]`.
pub fn run(replace: bool) -> Result<i32> {
    let (cfg, cfg_error) = Config::load();
    if let Some(e) = cfg_error {
        eprintln!("telegraph: {e}; using the defaults");
    }
    let Some(lock) = Listener::lock()? else {
        eprintln!(
            "telegraph: {}",
            telegraph_core::transport::AlreadyRunning(paths::socket_path())
        );
        return Ok(telegraph_core::transport::ALREADY_RUNNING);
    };
    let store = Store::open(&paths::db_file())?;
    let now = now_ms();
    let before = now.saturating_sub(cfg.history.keep_days as u64 * 86_400_000);
    store.prune(before)?;
    telegraph_core::image::prune(&paths::images_dir(), cfg.history.keep_days);
    let desk = Desk::new(
        Timing::from_config(&cfg),
        store.max_id()?.saturating_add(1),
        store.unread()?,
        load_dnd(),
    );
    let (sig_tx, sig_rx) = mpsc::channel::<Signal>();
    let (store_tx, store_rx) = mpsc::channel::<StoreOp>();
    let board = std::env::var_os("TELEGRAPH_NO_BOARD").is_none_or(|v| v.is_empty() || v == "0");
    let keep_days = cfg.history.keep_days;
    let d: Shared = Arc::new(Daemon {
        state: Mutex::new(State {
            desk,
            cfg,
            bars: vec![],
            boards: vec![],
            pending: None,
            board_started: None,
            session: Session::current(),
            last_bar: String::new(),
            next_sub: 0,
        }),
        cv: Condvar::new(),
        signals: sig_tx,
        store: store_tx,
        board,
    });
    std::thread::spawn(move || store_thread(store, store_rx, keep_days));

    // The interfaces first, then the name: a call that arrives as soon as
    // the name is ours finds them.
    let conn = zbus::block_on(
        zbus::connection::Builder::session()
            .serve_at(dbus::PATH, dbus::Notifications { d: d.clone() })
            .serve_at(dbus::PATH, dbus::Control { d: d.clone() })
            .build(),
    )
    .context("connecting to the session bus")?;
    let mut flags = zbus::fdo::RequestNameFlags::DO_NOT_QUEUE;
    if replace {
        flags |= zbus::fdo::RequestNameFlags::REPLACE_EXISTING;
    }
    let reply = match zbus::block_on(conn.request_name_with_flags(dbus::NAME, flags)) {
        Err(zbus::Error::NameTaken) => zbus::fdo::RequestNameReply::Exists,
        r => r.context("asking for org.freedesktop.Notifications")?,
    };
    if !matches!(reply, zbus::fdo::RequestNameReply::PrimaryOwner) {
        return Err(anyhow!(
            "another notification daemon owns {} (swaync, dunst or mako?); stop it first{}",
            dbus::NAME,
            if replace {
                ""
            } else {
                ", or run `telegraph daemon --replace`"
            }
        ));
    }
    {
        let conn = conn.clone();
        std::thread::spawn(move || {
            for s in sig_rx {
                if let Err(e) = dbus::emit(&conn, &s) {
                    eprintln!("telegraph: signal {s:?}: {e}");
                }
            }
        });
    }
    {
        let conn = conn.clone();
        std::thread::spawn(move || watch_bus(conn));
    }
    let listener = Listener::bind_locked(lock)?;
    eprintln!(
        "telegraph: {} owns {} (history {})",
        telegraph_core::version(),
        dbus::NAME,
        paths::tilde(&paths::db_file())
    );
    {
        let d = d.clone();
        std::thread::spawn(move || clock(d));
    }
    // The popups need the drawer process; start it now rather than on the
    // first notification, inside a Wayland session.
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        let mut st = d.lock();
        start_board(&d, &mut st);
    }
    loop {
        match listener.accept() {
            Ok(stream) => {
                let d = d.clone();
                std::thread::spawn(move || handle(d, stream));
            }
            Err(e) => {
                eprintln!("telegraph: accept: {e}");
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

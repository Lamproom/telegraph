//! The daemon: `org.freedesktop.Notifications` on the session bus, the
//! socket the bar, the drawer and the CLI use, and the threads around the
//! desk (`telegraph_core::desk`), which holds every rule.
//!
//! - D-Bus calls and socket requests change the desk under one lock and
//!   hand its effects on: history writes to the store thread, signals to
//!   the signal thread (in order), redraws to the subscribers.
//! - The clock thread sleeps until the next popup is due and ticks the desk.
//! - The drawer process (`telegraph-board`) draws the popups and the
//!   drawer. It is started on the first popup or drawer open, and again
//!   when it is needed and gone.

use crate::dbus::{self, Signal};
use anyhow::{Context, Result, anyhow};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use telegraph_core::config::Config;
use telegraph_core::desk::{Arrival, Desk, Effect, Now, Timing};
use telegraph_core::image::{self, ImageCache, Pixels, Reserve};
use telegraph_core::model::{Incoming, Note, Snapshot, State as NoteState};
use telegraph_core::paths;
use telegraph_core::protocol::{Event, Reply, Request, Session, ShareHealth, SubKind};
use telegraph_core::store::{self, Store};
use telegraph_core::transport::{Listener, Stream};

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
    /// Why the last try to start the drawer failed; `None` once one
    /// connects.
    board_error: Option<String>,
    /// What is wrong with the history.
    history_error: Option<String>,
    /// Ids up to this one are written down as in use.
    reserved: u32,
    /// Who shares the screen, and whether that can be seen at all.
    share: ShareHealth,
    last_bar: String,
    last_notes_rev: Option<u64>,
    next_sub: u64,
}

impl State {
    /// The desk's snapshot, and what keeps the daemon from its whole job.
    fn snapshot(&self) -> Snapshot {
        let blind = self
            .share
            .error
            .as_ref()
            .map(|e| format!("Screen shares cannot be seen, so popups may show in one: {e}"));
        self.desk
            .snapshot()
            .with_problems(self.history_error.iter().cloned().chain(blind))
    }
}

/// Now, for the desk.
fn now() -> Now {
    static START: OnceLock<Instant> = OnceLock::new();
    Now {
        wall: telegraph_core::now_ms(),
        steady: START.get_or_init(Instant::now).elapsed().as_millis() as u64,
    }
}

/// Bounded queue of pending `image-data` PNG writes.
const IMAGE_QUEUE: usize = 32;

enum ImageOp {
    Ensure {
        hash: u64,
        bytes: usize,
        dir: PathBuf,
        path: PathBuf,
        px: Pixels,
    },
}

pub struct Daemon {
    state: Mutex<State>,
    /// Wakes the clock thread when a popup's time changes.
    cv: Condvar,
    signals: mpsc::Sender<Signal>,
    store: mpsc::Sender<StoreOp>,
    image_cache: Arc<Mutex<ImageCache>>,
    images: mpsc::SyncSender<ImageOp>,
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
    SaveDnd(bool),
    Prune(u64),
    ReserveIds(u32),
    /// Write everything that waits, then say so.
    Flush(mpsc::Sender<()>),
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
/// out in the order they happened. Returns whether to start the drawer
/// ([`spawn_board`]) after the lock is dropped.
fn apply(d: &Shared, st: &mut State, fx: Vec<Effect>) -> bool {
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
            Effect::ActivationToken { id, token } => {
                let _ = d.signals.send(Signal::ActivationToken { id, token });
            }
            Effect::Invoked { id, key } => {
                let _ = d.signals.send(Signal::Invoked { id, key });
            }
            Effect::Dnd(on) => {
                let _ = d.signals.send(Signal::Dnd(on));
                let _ = d.store.send(StoreOp::SaveDnd(on));
            }
            Effect::Changed => changed = true,
        }
    }
    let launch = changed && refresh(d, st, false);
    d.cv.notify_all();
    launch
}

/// Sends the bar its line (when unread notes changed) and the drawer either
/// a full snapshot or a popup-only update. Returns whether to start the
/// drawer after dropping the lock.
fn refresh(d: &Shared, st: &mut State, force_snapshot: bool) -> bool {
    let rev = st.desk.notes_rev();
    let rev_changed = st.last_notes_rev != Some(rev);
    let popups = st.desk.has_popups();
    let boards_need_launch = if rev_changed || force_snapshot {
        st.last_notes_rev = Some(rev);
        let snap = st.snapshot();
        {
            let line = serde_json::to_string(&telegraph_core::bar::line(&snap, &st.cfg.bar))
                .unwrap_or_default();
            if line != st.last_bar {
                broadcast(&mut st.bars, &line);
                st.last_bar = line;
            }
        }
        broadcast(
            &mut st.boards,
            &event_line(&Event::Snapshot {
                snapshot: Box::new(snap),
            }),
        ) == 0
            && popups
    } else {
        let shown = st.desk.popups();
        broadcast(
            &mut st.boards,
            &event_line(&Event::Popups { popups: shown }),
        ) == 0
            && popups
    };
    boards_need_launch && take_board_launch(d, st, false)
}

/// Validates and hashes `px` without allocating; on a fresh cache hit or
/// already in-flight hash skips disk I/O and the worker queue completely,
/// otherwise reserves its byte budget and queues PNG encoding or an mtime
/// touch off the bus runtime.
pub fn queue_image(d: &Shared, dir: &Path, px: Pixels) -> Result<PathBuf> {
    let hash = px.validated_hash()?;
    let path = image::image_path(dir, hash);
    let bytes = px.data.len();
    let reserve = d
        .image_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .try_reserve(hash, bytes, Instant::now());
    match reserve {
        Reserve::Skip => return Ok(path),
        Reserve::Full => return Err(anyhow!("image queue full")),
        Reserve::Enqueue => {}
    }
    match d.images.try_send(ImageOp::Ensure {
        hash,
        bytes,
        dir: dir.to_path_buf(),
        path: path.clone(),
        px,
    }) {
        Ok(()) => Ok(path),
        Err(err) => {
            d.image_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .finish(hash, bytes, false, Instant::now());
            match err {
                mpsc::TrySendError::Full(_) => Err(anyhow!("image queue full")),
                mpsc::TrySendError::Disconnected(_) => Err(anyhow!("image worker stopped")),
            }
        }
    }
}

fn image_ready(d: &Shared, path: &Path) {
    let target = path.to_string_lossy();
    let launch = {
        let mut st = d.lock();
        st.desk.has_image(&target) && refresh(d, &mut st, true)
    };
    if launch {
        spawn_board(d);
    }
}

fn image_thread(d: Shared, rx: mpsc::Receiver<ImageOp>) {
    for op in rx {
        match op {
            ImageOp::Ensure {
                hash,
                bytes,
                dir,
                path,
                px,
            } => match image::write_if_missing(&dir, &path, &px) {
                Ok(wrote) => {
                    d.image_cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .finish(hash, bytes, true, Instant::now());
                    if wrote {
                        image_ready(&d, &path);
                    }
                }
                Err(e) => {
                    d.image_cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .finish(hash, bytes, false, Instant::now());
                    eprintln!("telegraph: image {}: {e:#}", path.display());
                }
            },
        }
    }
}

pub fn notify(d: &Shared, inc: Incoming) -> u32 {
    let arrival = Arrival::from(inc);
    let (id, launch) = {
        let mut st = d.lock();
        let (id, fx) = st.desk.notify(arrival, now());
        // Written down well before they are used, so the store may lag.
        if id.saturating_add(store::ID_BLOCK / 2) > st.reserved {
            st.reserved = id.saturating_add(store::ID_BLOCK);
            let _ = d.store.send(StoreOp::ReserveIds(st.reserved));
        }
        let launch = apply(d, &mut st, fx);
        (id, launch)
    };
    if launch {
        spawn_board(d);
    }
    id
}

pub fn close(d: &Shared, id: u32) {
    let launch = {
        let mut st = d.lock();
        let fx = st.desk.close(id, now());
        apply(d, &mut st, fx)
    };
    if launch {
        spawn_board(d);
    }
}

/// Turns do not disturb on or off, or over with `None`, and returns what it
/// is now. `announce` false leaves PropertiesChanged to the caller.
pub fn set_dnd(d: &Shared, on: Option<bool>, announce: bool) -> bool {
    let (on, launch) = {
        let mut st = d.lock();
        let on = on.unwrap_or(!st.desk.dnd());
        let mut fx = st.desk.set_dnd(on, now());
        if !announce && fx.iter().any(|e| matches!(e, Effect::Dnd(_))) {
            fx.retain(|e| !matches!(e, Effect::Dnd(_)));
            let _ = d.store.send(StoreOp::SaveDnd(on));
        }
        (on, apply(d, &mut st, fx))
    };
    if launch {
        spawn_board(d);
    }
    on
}

/// Something shares the screen or no longer does, or the watch lost or found
/// PipeWire.
fn share_changed(d: &Shared, health: ShareHealth) {
    let launch = {
        let mut st = d.lock();
        for line in share_log(&st.share, &health) {
            eprintln!("telegraph: {line}");
        }
        let on = health.active();
        let said = st.share.error != health.error;
        st.share = health;
        let fx = st.desk.set_sharing(on, now());
        let launch = apply(d, &mut st, fx);
        (said && refresh(d, &mut st, true)) || launch
    };
    if launch {
        spawn_board(d);
    }
}

/// What the log says about a change in the share watch.
fn share_log(before: &ShareHealth, now: &ShareHealth) -> Vec<String> {
    let mut lines = vec![];
    match &now.error {
        Some(e) if before.error != now.error => lines.push(format!(
            "cannot see screen shares through PipeWire, so popups may show in one: {e}"
        )),
        None if now.pipewire && !before.pipewire => {
            lines.push("watching PipeWire for screen shares".into());
        }
        _ => {}
    }
    if before.compositor != now.compositor
        && let Some(c) = &now.compositor
    {
        lines.push(format!("screen shares: {c}"));
    }
    match (before.active(), now.active()) {
        (false, true) => lines.push(format!(
            "the screen is shared ({}): popups held",
            now.sources.join(", ")
        )),
        (true, false) => lines.push("the screen is no longer shared".into()),
        _ => {}
    }
    lines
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

/// Marks a board launch attempt under lock, or says no when disabled or
/// throttled.
fn take_board_launch(d: &Shared, st: &mut State, force: bool) -> bool {
    if !d.board
        || (!force
            && st
                .board_started
                .is_some_and(|t| t.elapsed() < Duration::from_secs(5)))
    {
        return false;
    }
    st.board_started = Some(Instant::now());
    true
}

/// Whether the compositor of `s` still has its socket.
fn session_is_there(s: &Session) -> bool {
    let Some(name) = &s.wayland_display else {
        return false;
    };
    let dir = std::env::var_os("XDG_RUNTIME_DIR").unwrap_or_default();
    Path::new(&dir).join(name).exists()
}

/// The session systemd's user manager knows now.
fn systemd_session() -> Option<Session> {
    let out = std::process::Command::new("systemctl")
        .args(["--user", "show-environment"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    Session::parse_environment(&String::from_utf8_lossy(&out.stdout))
}

/// Starts `telegraph-board` on a thread of its own: a D-Bus call must not
/// wait for another process. Call outside `d.lock()`.
fn spawn_board(d: &Shared) {
    let d = d.clone();
    std::thread::spawn(move || {
        let error = run_board(&d).err();
        let mut st = d.lock();
        if st.boards.is_empty()
            && let Some(e) = error
        {
            eprintln!("telegraph: {e}");
            st.board_error = Some(e);
        }
    });
}

/// Runs `telegraph-board` until it exits, preferring the one installed next
/// to `telegraph`. An error says why it could not do its work.
fn run_board(d: &Shared) -> Result<(), String> {
    let mut session = d.lock().session.clone();
    // The bus can start the daemon before there is a compositor, and a new
    // login has another one.
    if !session.as_ref().is_some_and(session_is_there)
        && let Some(s) = systemd_session()
    {
        d.lock().session = Some(s.clone());
        session = Some(s);
    }
    if session.is_none() {
        return Err("popups cannot show: no Wayland session to show them in".into());
    }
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
    for (var, value) in session.as_ref().map(Session::vars).into_iter().flatten() {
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
    let name = bin.to_string_lossy();
    let status = cmd
        .spawn()
        .and_then(|mut child| child.wait())
        .map_err(|e| format!("cannot start {name}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "{name} ended with {status}; see {}",
            paths::tilde(&paths::board_log())
        ))
    }
}

/// Delivers a show or toggle to the drawer, reserving a launch when none is
/// connected.
fn to_board(d: &Shared, st: &mut State, ev: Event, session: Option<Session>) -> bool {
    if session.is_some() {
        st.session = session;
    }
    if broadcast(&mut st.boards, &event_line(&ev)) > 0 {
        return false;
    }
    let show = match ev {
        Event::Toggle { anchor } | Event::Show { anchor } => Event::Show { anchor },
        other => other,
    };
    if matches!(show, Event::Hide) {
        return false;
    }
    st.pending = Some(show);
    // A click is worth starting it now, however recent the last try.
    take_board_launch(d, st, true)
}

fn subscribe(d: &Shared, kind: SubKind, w: Stream) -> Option<u64> {
    let mut st = d.lock();
    st.next_sub += 1;
    let id = st.next_sub;
    let sub = Sub::new(id, w);
    match kind {
        SubKind::Board => {
            let mut ok = sub.send(&event_line(&Event::Snapshot {
                snapshot: Box::new(st.snapshot()),
            }));
            if let Some(p) = st.pending.take() {
                ok &= sub.send(&event_line(&p));
            }
            ok.then(|| st.boards.push(sub))?;
            st.board_error = None;
        }
        SubKind::Bar => {
            let line =
                serde_json::to_string(&telegraph_core::bar::line(&st.snapshot(), &st.cfg.bar))
                    .unwrap_or_default();
            sub.send(&line).then(|| st.bars.push(sub))?;
        }
    }
    Some(id)
}

/// A subscriber's connection ended. A drawer that goes takes the pointer
/// with it: popups it held run again, and it comes back when needed.
fn unsubscribe(d: &Shared, id: u64) {
    let launch = {
        let mut st = d.lock();
        st.bars.retain(|s| s.id != id);
        let had = st.boards.len();
        st.boards.retain(|s| s.id != id);
        if st.boards.len() < had && st.boards.is_empty() {
            st.desk.release_all(now());
            d.cv.notify_all();
            st.desk.has_popups() && take_board_launch(d, &mut st, false)
        } else {
            false
        }
    };
    if launch {
        spawn_board(d);
    }
}

/// Exits once the history has everything. Call outside `d.lock()`: the
/// store thread takes it too.
fn leave(d: &Shared) -> ! {
    let (tx, rx) = mpsc::channel();
    let _ = d.store.send(StoreOp::Flush(tx));
    let _ = rx.recv_timeout(Duration::from_secs(3));
    std::process::exit(0);
}

fn retire(d: &Shared) -> ! {
    broadcast(&mut d.lock().boards, &event_line(&Event::Quit));
    std::thread::sleep(Duration::from_millis(200));
    leave(d)
}

/// Blocks SIGTERM and SIGINT in this thread and the ones it starts, and
/// returns the set for [`wait_for_end`]. Programs the daemon starts get an
/// empty mask again: std clears it.
fn block_end_signals() -> libc::sigset_t {
    // SAFETY: plain calls on a set that `sigemptyset` initializes.
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    }
}

/// `systemctl stop` and Ctrl-C: nothing that waits to be written is lost.
fn wait_for_end(d: &Shared, set: libc::sigset_t) {
    let mut sig = 0;
    // SAFETY: both point at values that live through the call.
    if unsafe { libc::sigwait(&set, &mut sig) } == 0 {
        leave(d);
    }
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
            Request::Ping => {
                // One lock for both: a second in the same expression would
                // wait for the first forever.
                let st = d.lock();
                Reply {
                    version: Some(telegraph_core::version()),
                    stale: paths::exe_replaced(),
                    pid: Some(std::process::id()),
                    board_error: st.board_error.clone(),
                    history_error: st.history_error.clone(),
                    ..Reply::ok()
                }
            }
            Request::Quit => {
                let _ = send_line(
                    &mut writer,
                    &serde_json::to_string(&Reply::ok()).unwrap_or_default(),
                );
                retire(&d);
            }
            Request::Snapshot => {
                let st = d.lock();
                Reply {
                    snapshot: Some(Box::new(st.snapshot())),
                    share: Some(Box::new(st.share.clone())),
                    ..Reply::ok()
                }
            }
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
                let launch = {
                    let mut st = d.lock();
                    to_board(&d, &mut st, Event::Toggle { anchor }, session)
                };
                if launch {
                    spawn_board(&d);
                }
                Reply::ok()
            }
            Request::Show { anchor, session } => {
                let launch = {
                    let mut st = d.lock();
                    to_board(&d, &mut st, Event::Show { anchor }, session)
                };
                if launch {
                    spawn_board(&d);
                }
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
                let mut st = d.lock();
                broadcast(&mut st.boards, &event_line(&Event::HideForCapture { ms }));
                Reply {
                    hidden: Some(st.desk.has_popups()),
                    ..Reply::ok()
                }
            }
            Request::Dismiss { id } => {
                let launch = {
                    let mut st = d.lock();
                    let fx = st.desk.dismiss(id, now());
                    apply(&d, &mut st, fx)
                };
                if launch {
                    spawn_board(&d);
                }
                Reply::ok()
            }
            Request::DismissMany { ids } => {
                let launch = {
                    let mut st = d.lock();
                    let fx = st.desk.dismiss_many(&ids, now());
                    apply(&d, &mut st, fx)
                };
                if launch {
                    spawn_board(&d);
                }
                Reply::ok()
            }
            Request::Invoke { id, action, token } => {
                let (reply, launch) = {
                    let mut st = d.lock();
                    match st.desk.invoke(id, &action, token, now()) {
                        Ok(fx) => (Reply::ok(), apply(&d, &mut st, fx)),
                        Err(e) => (Reply::err(e), false),
                    }
                };
                if launch {
                    spawn_board(&d);
                }
                reply
            }
            Request::Hover { id, on } => {
                let mut st = d.lock();
                st.desk.hover(id, on, now());
                d.cv.notify_all();
                Reply::ok()
            }
            Request::ClearAll => {
                let launch = {
                    let mut st = d.lock();
                    let fx = st.desk.clear_all(now());
                    apply(&d, &mut st, fx)
                };
                if launch {
                    spawn_board(&d);
                }
                Reply::ok()
            }
            Request::ClearRoutine => {
                let launch = {
                    let mut st = d.lock();
                    let fx = st.desk.clear_routine(now());
                    apply(&d, &mut st, fx)
                };
                if launch {
                    spawn_board(&d);
                }
                Reply::ok()
            }
            Request::ClearWaiting => {
                let launch = {
                    let mut st = d.lock();
                    let fx = st.desk.clear_waiting(now());
                    apply(&d, &mut st, fx)
                };
                if launch {
                    spawn_board(&d);
                }
                Reply::ok()
            }
            Request::Dnd { on } => Reply {
                dnd: Some(set_dnd(&d, on, true)),
                ..Reply::ok()
            },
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
        let at = now();
        let fx = st.desk.tick(at);
        let mut launch = !fx.is_empty() && apply(&d, &mut st, fx);
        if pruned.elapsed() >= PRUNE_EVERY {
            pruned = Instant::now();
            let before = at
                .wall
                .saturating_sub(st.cfg.history.keep_days as u64 * 86_400_000);
            let _ = d.store.send(StoreOp::Prune(before));
            let fx = st.desk.forget(before);
            launch |= apply(&d, &mut st, fx);
        }
        if launch {
            drop(st);
            spawn_board(&d);
            st = d.lock();
            continue;
        }
        let wait = st
            .desk
            .next_deadline()
            .map(|t| Duration::from_millis(t.saturating_sub(now().steady).max(1)))
            .unwrap_or(PRUNE_EVERY)
            .min(PRUNE_EVERY);
        st =
            d.cv.wait_timeout(st, wait)
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
    }
}

/// A progress notification is written at most this often while only its
/// progress moves.
const PROGRESS_EVERY: Duration = Duration::from_secs(1);

type Put = (Box<Note>, Option<serde_json::Value>);

/// Holds back rows that differ from the last one written only in progress:
/// a copy that reports ten times a second is one write a second.
#[derive(Default)]
struct Pace {
    /// The last row written of each open progress notification, and when.
    written: HashMap<u32, (Box<Note>, Instant)>,
    held: HashMap<u32, Put>,
}

impl Pace {
    /// The row to write now, if any.
    fn put(
        &mut self,
        note: Box<Note>,
        hints: Option<serde_json::Value>,
        now: Instant,
    ) -> Option<Put> {
        let id = note.id;
        // Hints that were held go with the row that replaces theirs.
        let hints = hints.or(self.held.remove(&id).and_then(|(_, h)| h));
        if note.state != NoteState::Unread || note.progress.is_none() {
            self.written.remove(&id);
            return Some((note, hints));
        }
        let only_progress = self.written.get(&id).is_some_and(|(last, at)| {
            now < *at + PROGRESS_EVERY
                && Note {
                    progress: note.progress,
                    updated: note.updated,
                    ..(**last).clone()
                } == *note
        });
        if only_progress {
            self.held.insert(id, (note, hints));
            return None;
        }
        self.written.insert(id, (note.clone(), now));
        Some((note, hints))
    }

    /// When the next held row is due.
    fn due(&self) -> Option<Instant> {
        self.held
            .keys()
            .filter_map(|id| self.written.get(id))
            .map(|(_, at)| *at + PROGRESS_EVERY)
            .min()
    }

    /// Takes the held rows that are due, or all of them.
    fn take(&mut self, now: Instant, all: bool) -> Vec<Put> {
        let ids: Vec<u32> = self
            .held
            .keys()
            .filter(|id| {
                all || self
                    .written
                    .get(id)
                    .is_none_or(|(_, at)| *at + PROGRESS_EVERY <= now)
            })
            .copied()
            .collect();
        ids.into_iter()
            .filter_map(|id| {
                let put = self.held.remove(&id)?;
                self.written.insert(id, (put.0.clone(), now));
                Some(put)
            })
            .collect()
    }
}

fn store_thread(d: Shared, store: Store, rx: mpsc::Receiver<StoreOp>) {
    let mut pace = Pace::default();
    loop {
        let first = match pace.due() {
            Some(t) => rx.recv_timeout(t.saturating_duration_since(Instant::now())),
            None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        let mut ops = match first {
            Ok(op) => vec![op],
            Err(mpsc::RecvTimeoutError::Timeout) => vec![],
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        };
        ops.extend(rx.try_iter());
        let (mut wrote, mut error, mut flushed) = (false, None, vec![]);
        let mut write = |puts: Vec<Put>| {
            for (note, hints) in puts {
                wrote = true;
                if let Err(e) = store.put(&note, hints.as_ref()) {
                    error = Some(e);
                }
            }
        };
        for op in ops {
            let done = match op {
                StoreOp::Put(n, hints) => {
                    write(pace.put(n, hints, Instant::now()).into_iter().collect());
                    Ok(())
                }
                StoreOp::SaveDnd(on) => {
                    save_dnd(on);
                    Ok(())
                }
                StoreOp::ReserveIds(upto) => store.reserve_ids(upto),
                StoreOp::Prune(before) => store.prune(before).map(|_| {
                    let keep_days = d.lock().cfg.history.keep_days;
                    if telegraph_core::image::prune(&paths::images_dir(), keep_days) > 0 {
                        d.image_cache
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .clear_known();
                    }
                }),
                StoreOp::Flush(tx) => {
                    write(pace.take(Instant::now(), true));
                    flushed.push(tx);
                    Ok(())
                }
            };
            if let Err(e) = done {
                eprintln!("telegraph: history: {e:#}");
            }
        }
        write(pace.take(Instant::now(), false));
        for tx in flushed {
            let _ = tx.send(());
        }
        if wrote {
            history_written(&d, error);
        }
    }
}

/// Tells the drawer to read the history again, and everyone when it can no
/// longer be written, or can again.
fn history_written(d: &Shared, error: Option<anyhow::Error>) {
    const CANNOT: &str = "New notifications are not reaching the history: ";
    let launch = {
        let mut st = d.lock();
        broadcast(&mut st.boards, &event_line(&Event::History));
        let failing = st
            .history_error
            .as_ref()
            .is_some_and(|e| e.starts_with(CANNOT));
        match error {
            Some(e) => {
                eprintln!("telegraph: history: {e:#}");
                let said = format!("{CANNOT}{e:#}");
                let news = st.history_error.as_ref() != Some(&said);
                st.history_error = Some(said);
                news && refresh(d, &mut st, true)
            }
            None if failing => {
                st.history_error = None;
                refresh(d, &mut st, true)
            }
            None => false,
        }
    };
    if launch {
        spawn_board(d);
    }
}

/// Exits when the bus goes away or another daemon takes the name: the
/// signal stream ends, or says so.
fn watch_bus(d: Shared, conn: zbus::Connection) {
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
                leave(&d);
            }
            Some(Ok(m)) => {
                let name: Option<String> = m.body().deserialize::<String>().ok();
                if name.as_deref() == Some(dbus::NAME) {
                    eprintln!("telegraph: another notification daemon took {}", dbus::NAME);
                    leave(&d);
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
    // Before any thread starts, so they all have the signals blocked.
    let end = block_end_signals();
    let before = telegraph_core::now_ms().saturating_sub(cfg.history.keep_days as u64 * 86_400_000);
    let store::Start {
        store,
        next_id,
        unread,
        problem: history_error,
    } = store::start(&paths::db_file(), before)?;
    if let Some(p) = &history_error {
        eprintln!("telegraph: {p}");
    }
    telegraph_core::image::prune(&paths::images_dir(), cfg.history.keep_days);
    let desk = Desk::new(Timing::from_config(&cfg), next_id, unread, load_dnd());
    let (sig_tx, sig_rx) = mpsc::channel::<Signal>();
    let (store_tx, store_rx) = mpsc::channel::<StoreOp>();
    let (img_tx, img_rx) = mpsc::sync_channel::<ImageOp>(IMAGE_QUEUE);
    let board = std::env::var_os("TELEGRAPH_NO_BOARD").is_none_or(|v| v.is_empty() || v == "0");
    let share_quiet = cfg.share.quiet;
    let d: Shared = Arc::new(Daemon {
        state: Mutex::new(State {
            desk,
            cfg,
            bars: vec![],
            boards: vec![],
            pending: None,
            board_started: None,
            session: Session::current(),
            board_error: None,
            history_error,
            reserved: next_id.saturating_add(store::ID_BLOCK),
            share: ShareHealth {
                enabled: share_quiet,
                ..Default::default()
            },
            last_bar: String::new(),
            last_notes_rev: None,
            next_sub: 0,
        }),
        cv: Condvar::new(),
        signals: sig_tx,
        store: store_tx,
        image_cache: Arc::new(Mutex::new(ImageCache::default())),
        images: img_tx,
        board,
    });
    {
        let d = d.clone();
        std::thread::spawn(move || store_thread(d, store, store_rx));
    }
    {
        let d = d.clone();
        std::thread::spawn(move || wait_for_end(&d, end));
    }
    {
        let d = d.clone();
        std::thread::spawn(move || image_thread(d, img_rx));
    }
    // Before the name is ours, so a share already running holds the first
    // popup too. Kept until the daemon exits: dropping it ends the watch.
    let _share = share_quiet.then(|| {
        let d = d.clone();
        crate::share::watch(move |health| share_changed(&d, health))
    });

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
        let (d, conn) = (d.clone(), conn.clone());
        std::thread::spawn(move || watch_bus(d, conn));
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

#[cfg(test)]
mod tests {
    use super::*;

    fn copying(progress: u8) -> Box<Note> {
        let mut desk = Desk::new(Timing::default(), 1, vec![], false);
        let mut inc = Incoming {
            summary: "Copying".into(),
            ..Default::default()
        };
        inc.hints.value = Some(progress as i32);
        let (id, _) = desk.notify(inc, 1000 + progress as u64);
        let mut n = desk.note(id).unwrap().clone();
        n.at = 0;
        Box::new(n)
    }

    #[test]
    fn progress_is_written_once_a_second_and_never_lost() {
        let mut pace = Pace::default();
        let t = Instant::now();
        let ms = Duration::from_millis;
        let hints = Some(serde_json::json!({"value": 2}));
        assert!(pace.put(copying(1), None, t).is_some());
        assert!(pace.put(copying(2), hints.clone(), t + ms(100)).is_none());
        assert!(pace.put(copying(3), None, t + ms(200)).is_none());
        assert_eq!(pace.due(), Some(t + PROGRESS_EVERY));
        assert!(pace.take(t + ms(900), false).is_empty());
        let late = pace.take(t + ms(1000), false);
        assert_eq!(late[0].0.progress, Some(3));
        assert_eq!(late[0].1, hints, "held hints survive a newer row");
        // Its end is written at once, with what was held.
        assert!(pace.put(copying(4), hints.clone(), t + ms(1100)).is_none());
        let mut done = copying(4);
        done.state = NoteState::Closed;
        let (n, h) = pace.put(done, None, t + ms(1200)).unwrap();
        assert_eq!((n.state, h), (NoteState::Closed, hints));
        assert!(pace.due().is_none());
        // Another text is news.
        assert!(pace.put(copying(5), None, t + ms(1300)).is_some());
        let mut other = copying(6);
        other.summary = "Almost there".into();
        assert!(pace.put(other, None, t + ms(1400)).is_some());
    }
}

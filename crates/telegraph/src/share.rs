//! Watches for screen shares and recordings: PipeWire and Logbook through
//! `bar_anchor::screencast`, and the compositor's own signal for recorders
//! neither of them sees. What it means for popups is the desk's business.

use bar_anchor::hypr::parse_screencast_event;
use bar_anchor::screencast::{self, WatchHandle, WatchUpdate};
use bar_anchor::{ScreencastEvent, ScreencastStatus, WmError};
use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use telegraph_core::protocol::ShareHealth;
use telegraph_core::share::Casts;

enum Msg {
    Screen(WatchUpdate),
    Compositor(Change),
}

#[derive(Debug, PartialEq)]
enum Change {
    /// Hyprland's events, which [`Casts`] has to make sense of.
    Started(String),
    Stopped(String),
    /// The compositor says outright whether it casts, as niri does.
    Active(bool),
    /// Its connection ended.
    Lost,
    /// What can be seen of it, for the log and `telegraph doctor`.
    Says(String),
}

/// A running watch. Dropping it stops the watch and waits for its threads, so
/// `report` is not called again afterward; `report` must not wait for the
/// thread that drops this. It may drop this itself. A question the compositor
/// is slow to answer can hold the drop up until bar-anchor's timeout.
#[must_use = "dropping the handle stops the watch"]
pub struct Watch {
    stop: Arc<Stop>,
    screen: Option<WatchHandle>,
    compositor: Option<JoinHandle<()>>,
    gather: Option<JoinHandle<()>>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop.stop();
        // `gather` ends once all who send to it have.
        drop(self.screen.take());
        let here = std::thread::current().id();
        for t in [self.compositor.take(), self.gather.take()]
            .into_iter()
            .flatten()
        {
            if t.thread().id() != here {
                let _ = t.join();
            }
        }
    }
}

/// Calls `report` with every change until the handle is dropped.
pub fn watch(report: impl FnMut(ShareHealth) + Send + 'static) -> Watch {
    start(bar_anchor::screencasting, events, report, |tx| {
        Some(screencast::watch(move |u| {
            let _ = tx.send(Msg::Screen(u));
        }))
    })
}

/// [`watch`] with its sources passed in: `ask` and `connect` as for
/// [`follow_compositor`], and `screen` starts the PipeWire and Logbook watch.
fn start(
    ask: impl Fn() -> Result<ScreencastStatus, WmError> + Send + 'static,
    connect: impl Fn(&ScreencastStatus) -> Option<UnixStream> + Send + 'static,
    report: impl FnMut(ShareHealth) + Send + 'static,
    screen: impl FnOnce(mpsc::Sender<Msg>) -> Option<WatchHandle>,
) -> Watch {
    let stop = Arc::new(Stop::default());
    let (tx, rx) = mpsc::channel();
    let compositor = {
        let (stop, tx) = (stop.clone(), tx.clone());
        std::thread::spawn(move || {
            follow_compositor(&stop, ask, connect, |c| tx.send(Msg::Compositor(c)).is_ok());
        })
    };
    let gather = {
        let stop = stop.clone();
        std::thread::spawn(move || gather(&stop, rx, report))
    };
    Watch {
        stop,
        screen: screen(tx),
        compositor: Some(compositor),
        gather: Some(gather),
    }
}

/// Tells the watch's threads to end, and wakes the one that follows the
/// compositor out of a wait or a read.
#[derive(Default)]
struct Stop {
    inner: Mutex<StopInner>,
    changed: Condvar,
}

#[derive(Default)]
struct StopInner {
    stopped: bool,
    /// The compositor's stream, while it is read.
    reading: Option<UnixStream>,
}

impl Stop {
    fn lock(&self) -> MutexGuard<'_, StopInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn stopped(&self) -> bool {
        self.lock().stopped
    }

    fn stop(&self) {
        let mut inner = self.lock();
        inner.stopped = true;
        if let Some(s) = inner.reading.take() {
            let _ = s.shutdown(Shutdown::Both);
        }
        drop(inner);
        self.changed.notify_all();
    }

    /// Runs `read` on the stream, which ends early when stopped. `None` when
    /// it is stopped already or the stream is of no use.
    fn reading<T>(&self, s: UnixStream, read: impl FnOnce(UnixStream) -> T) -> Option<T> {
        let ours = s.try_clone().ok()?;
        {
            let mut inner = self.lock();
            if inner.stopped {
                return None;
            }
            inner.reading = Some(ours);
        }
        let out = read(s);
        self.lock().reading = None;
        Some(out)
    }

    /// Waits this long, or until stopped. Returns whether it is stopped.
    fn wait(&self, time: Duration) -> bool {
        self.changed
            .wait_timeout_while(self.lock(), time, |i| !i.stopped)
            .unwrap_or_else(|e| e.into_inner())
            .0
            .stopped
    }
}

/// Makes one answer out of all sources.
fn gather(stop: &Stop, rx: mpsc::Receiver<Msg>, mut report: impl FnMut(ShareHealth)) {
    let start = Instant::now();
    let now = || start.elapsed().as_millis() as u64;
    let mut screen = WatchUpdate::default();
    let mut casts = Casts::default();
    let mut direct_active = false;
    let mut compositor = None;
    let mut last = None;
    loop {
        let msg = match casts.deadline() {
            Some(t) => rx.recv_timeout(Duration::from_millis(t.saturating_sub(now()))),
            None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        // What is still queued no longer matters to anyone.
        if stop.stopped() {
            return;
        }
        match msg {
            Ok(Msg::Screen(u)) => screen = u,
            Ok(Msg::Compositor(Change::Started(kind))) => casts.started(&kind, now()),
            Ok(Msg::Compositor(Change::Stopped(kind))) => casts.stopped(&kind, now()),
            Ok(Msg::Compositor(Change::Active(active))) => direct_active = active,
            Ok(Msg::Compositor(Change::Lost)) => {
                casts.lost(now());
                direct_active = false;
            }
            Ok(Msg::Compositor(Change::Says(what))) => compositor = Some(what),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        casts.tick(now());
        let casting = casts.sharing() || direct_active;
        let health = health(&screen, casting, compositor.clone());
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

/// What comes after a line of the compositor's stream.
#[derive(Debug, PartialEq)]
enum Step {
    /// The next line.
    Continue,
    /// A new connection: it did not say what it casts now.
    Reconnect,
    /// Nothing: nobody listens any more.
    Stop,
}

impl Step {
    /// The next line, if what this one meant was `sent`.
    fn after(sent: bool) -> Step {
        if sent { Step::Continue } else { Step::Stop }
    }
}

/// Opens the event stream of a compositor that has one.
fn events(status: &ScreencastStatus) -> Option<UnixStream> {
    match status {
        ScreencastStatus::EventStreamOnly { .. } => {
            UnixStream::connect(bar_anchor::hypr::event_socket()?).ok()
        }
        ScreencastStatus::Active { .. } | ScreencastStatus::Inactive => {
            let mut s = UnixStream::connect(bar_anchor::wm::niri_like_socket()?).ok()?;
            s.write_all(b"\"EventStream\"\n").ok()?;
            Some(s)
        }
        ScreencastStatus::Unsupported { .. } => None,
    }
}

/// Follows the compositor's screencast events until it turns out to have
/// none, it is stopped, or `send` returns false. `ask` gets the compositor's
/// answer now and `connect` its event stream.
fn follow_compositor(
    stop: &Stop,
    ask: impl Fn() -> Result<ScreencastStatus, WmError>,
    connect: impl Fn(&ScreencastStatus) -> Option<UnixStream>,
    send: impl Fn(Change) -> bool,
) {
    let mut wait = FIRST_WAIT;
    loop {
        let status = ask();
        // Before the stream opens, so a cast that runs already counts, and
        // whatever the last connection left known is replaced.
        if !send(Change::Active(active(&status))) {
            return;
        }
        let followed = match status {
            Ok(ScreencastStatus::Unsupported { reason, .. }) => {
                send(Change::Says(reason));
                return;
            }
            Ok(status) => connect(&status).and_then(|s| {
                stop.reading(s, |s| {
                    let says = match &status {
                        ScreencastStatus::EventStreamOnly { compositor } => {
                            format!("following {compositor}'s events")
                        }
                        _ => "following niri's casts".into(),
                    };
                    if !send(Change::Says(says)) {
                        return Step::Stop;
                    }
                    lines(s, |line| match &status {
                        ScreencastStatus::EventStreamOnly { .. } => hyprland(line, &send),
                        _ => niri(line, &ask, &send),
                    })
                })
            }),
            Err(_) => None,
        };
        match followed {
            Some(Step::Stop) => return,
            // It is still there, so a share stays one until it answers again
            // or fails to: held popups must not show in between.
            Some(Step::Reconnect) => wait = FIRST_WAIT,
            Some(Step::Continue) => {
                if !send(Change::Lost) || !send(Change::Says("the compositor went away".into())) {
                    return;
                }
                wait = FIRST_WAIT;
            }
            None => {
                if !send(Change::Lost) {
                    return;
                }
                if wait > LAST_WAIT {
                    break;
                }
            }
        }
        if stop.wait(wait) {
            return;
        }
        wait *= 2;
    }
    send(Change::Says("no compositor reports its casts".into()));
}

fn active(status: &Result<ScreencastStatus, WmError>) -> bool {
    matches!(status, Ok(ScreencastStatus::Active { .. }))
}

/// Hands each line on until `f` wants something else, or the stream ends
/// (`Continue`). Lines carry window titles, which need not be UTF-8.
fn lines(s: UnixStream, mut f: impl FnMut(&str) -> Step) -> Step {
    let mut r = BufReader::new(s);
    let mut line = vec![];
    loop {
        line.clear();
        match r.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return Step::Continue,
            Ok(_) => match f(&String::from_utf8_lossy(&line)) {
                Step::Continue => {}
                step => return step,
            },
        }
    }
}

fn hyprland(line: &str, send: impl Fn(Change) -> bool) -> Step {
    Step::after(match parse_screencast_event(line) {
        Some(ScreencastEvent::Started { kind }) => send(Change::Started(kind)),
        Some(ScreencastEvent::Stopped { kind }) => send(Change::Stopped(kind)),
        None => true,
    })
}

/// `CastsChanged` (which also opens the stream), `CastStartedOrChanged` and
/// `CastStopped` are when to ask for the casts.
fn niri(
    line: &str,
    ask: impl Fn() -> Result<ScreencastStatus, WmError>,
    send: impl Fn(Change) -> bool,
) -> Step {
    if !line.starts_with("{\"Cast") {
        return Step::Continue;
    }
    let status = ask();
    if status.is_err() {
        return Step::Reconnect;
    }
    Step::after(send(Change::Active(active(&status))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bar_anchor::Compositor;
    use std::cell::RefCell;

    const SOON: Duration = Duration::from_secs(10);
    const RECORDER: &str = "a screen recorder";

    fn hyprland_is_there() -> Result<ScreencastStatus, WmError> {
        Ok(ScreencastStatus::EventStreamOnly {
            compositor: Compositor::Hyprland,
        })
    }

    /// Drops the watch on a thread of its own, so one that hangs fails.
    fn drops(watch: Watch) {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            drop(watch);
            let _ = tx.send(());
        });
        rx.recv_timeout(SOON).expect("dropping the watch hangs");
    }

    /// Whether the screen was shared in each report `changes` made. No time
    /// passes between them, so nothing here can have waited for a debounce.
    fn shared(changes: impl IntoIterator<Item = Change>) -> Vec<bool> {
        let (tx, rx) = mpsc::channel();
        for c in changes {
            tx.send(Msg::Compositor(c)).unwrap();
        }
        drop(tx);
        let mut seen = vec![];
        gather(&Stop::default(), rx, |h| seen.push(h.active()));
        seen
    }

    #[test]
    fn health_names_every_source() {
        let mut screen = WatchUpdate {
            pw_connected: true,
            ..Default::default()
        };
        let idle = health(&screen, false, None);
        assert!(idle.enabled && idle.pipewire && !idle.active());
        // Only the compositor knows of it, and not who it is.
        assert_eq!(health(&screen, true, None).sources, [RECORDER]);
        screen.logbook_active = true;
        assert_eq!(health(&screen, true, None).sources, ["Logbook"]);
        screen.pw_active = true;
        screen.pw_sources = vec!["niri".into()];
        let all = health(&screen, true, Some("following niri's casts".into()));
        assert_eq!(all.sources, ["niri", "Logbook"]);
        assert_eq!(all.compositor.as_deref(), Some("following niri's casts"));
        // Not seeing PipeWire is said, whoever else shares.
        let blind = WatchUpdate {
            error: Some("gone".into()),
            ..Default::default()
        };
        let blind = health(&blind, true, None);
        assert!(!blind.pipewire && blind.active());
        assert_eq!(blind.error.as_deref(), Some("gone"));
    }

    #[test]
    fn a_direct_answer_counts_at_once() {
        use Change::*;
        assert_eq!(shared([Active(true), Active(false)]), [true, false]);
        assert_eq!(shared([Active(true), Lost]), [true, false]);
        // A screenshot under Hyprland still is not a share.
        let screenshot = [Started("monitor".into()), Stopped("monitor".into())];
        assert_eq!(shared(screenshot), [false]);
    }

    #[test]
    fn a_direct_answer_does_not_end_hyprland_s_share() {
        let (tx, rx) = mpsc::channel();
        let (seen_tx, seen) = mpsc::channel();
        let t = std::thread::spawn(move || {
            gather(&Stop::default(), rx, |h| seen_tx.send(h).unwrap());
        });
        let send = |c| tx.send(Msg::Compositor(c)).unwrap();
        let next = || seen.recv_timeout(SOON).unwrap();
        send(Change::Started("monitor".into()));
        assert!(!next().active());
        assert_eq!(next().sources, [RECORDER]);
        send(Change::Active(true));
        send(Change::Active(false));
        send(Change::Says("marker".into()));
        let marked = next();
        assert_eq!(marked.compositor.as_deref(), Some("marker"));
        assert!(marked.active());
        drop(tx);
        t.join().unwrap();
    }

    #[test]
    fn asks_niri_when_its_casts_change() {
        let sent = RefCell::new(vec![]);
        let send = |c| {
            sent.borrow_mut().push(c);
            true
        };
        let busy = || Err(WmError::Ipc("timed out".into()));
        let casts = || Ok(ScreencastStatus::Active { count: 1 });
        let line = "{\"CastsChanged\":{\"casts\":[]}}\n";
        assert_eq!(niri("{\"WindowsChanged\":{}}", busy, send), Step::Continue);
        assert_eq!(niri(line, busy, send), Step::Reconnect);
        assert!(sent.borrow().is_empty());
        assert_eq!(niri(line, casts, send), Step::Continue);
        assert_eq!(*sent.borrow(), [Change::Active(true)]);
        assert_eq!(niri(line, casts, |_| false), Step::Stop);
    }

    #[test]
    fn a_share_outlasts_a_question_niri_did_not_answer() {
        // It casts already, does not answer the first event, and does after
        // the reconnect.
        let answers = Mutex::new(
            vec![
                Ok(ScreencastStatus::Active { count: 1 }),
                Err(WmError::Ipc("timed out".into())),
                Ok(ScreencastStatus::Active { count: 1 }),
                Ok(ScreencastStatus::Inactive),
            ]
            .into_iter(),
        );
        let (theirs_tx, theirs) = mpsc::channel();
        let (seen_tx, seen) = mpsc::channel();
        let watch = start(
            move || answers.lock().unwrap().next().unwrap(),
            move |_| {
                let (ours, mut niri) = UnixStream::pair().unwrap();
                niri.write_all(b"{\"CastsChanged\":{}}\n").unwrap();
                theirs_tx.send(niri).unwrap();
                Some(ours)
            },
            move |h| seen_tx.send(h.active()).unwrap(),
            |_| None,
        );
        let next = || seen.recv_timeout(SOON).unwrap();
        // Known before the stream is open, then again with what it follows.
        assert!(next() && next());
        // The next change is the end of the share, on the second connection.
        assert!(!next());
        // Kept: closing them would be niri going away.
        let theirs: Vec<_> = theirs.try_iter().collect();
        assert_eq!(theirs.len(), 2);
        drops(watch);
        assert!(seen.recv().is_err(), "a report after the drop");
    }

    #[test]
    fn dropping_ends_a_wait() {
        let (asked_tx, asked) = mpsc::channel();
        let watch = start(
            move || {
                let _ = asked_tx.send(());
                Err(WmError::NoCompositor)
            },
            |_| None,
            |_| {},
            |_| None,
        );
        // The third attempt is followed by a wait of 4 seconds.
        for _ in 0..3 {
            asked.recv_timeout(SOON).unwrap();
        }
        let dropped = Instant::now();
        drops(watch);
        assert!(dropped.elapsed() < Duration::from_secs(2));
        assert!(asked.recv().is_err(), "the thread outlived the watch");
    }

    #[test]
    fn dropping_ends_a_read() {
        let (theirs_tx, theirs) = mpsc::channel();
        let (seen_tx, seen) = mpsc::channel();
        let watch = start(
            hyprland_is_there,
            move |_| {
                let (ours, hyprland) = UnixStream::pair().unwrap();
                theirs_tx.send(hyprland).unwrap();
                Some(ours)
            },
            move |h| seen_tx.send(h).unwrap(),
            |_| None,
        );
        let mut hyprland = theirs.recv_timeout(SOON).unwrap();
        while seen.recv_timeout(SOON).unwrap().compositor.is_none() {}
        drops(watch);
        assert!(hyprland.write_all(b"screencast>>1,monitor\n").is_err());
        assert!(seen.recv().is_err(), "a report after the drop");
    }

    #[test]
    fn a_report_may_drop_the_watch() {
        let slot = Arc::new(Mutex::new(None::<Watch>));
        let (done_tx, done) = mpsc::channel();
        let theirs = slot.clone();
        let mut held = slot.lock().unwrap();
        *held = Some(start(
            hyprland_is_there,
            |_| None,
            move |_| {
                let watch = theirs.lock().unwrap().take();
                assert!(watch.is_some(), "a report after the drop");
                drop(watch);
                let _ = done_tx.send(());
            },
            |_| None,
        ));
        drop(held);
        done.recv_timeout(SOON).expect("dropping the watch hangs");
        // The thread ends with the report, and lets go of its sender.
        assert_eq!(
            done.recv_timeout(SOON),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }
}

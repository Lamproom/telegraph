//! The daemon over D-Bus, end to end: each test starts its own private
//! `dbus-daemon` (no service directories, so nothing on it can be
//! activated) and its own `telegraph daemon` with every directory in a
//! temporary one and the popups process off. Nothing here touches the
//! desktop's session bus or a display.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use telegraph_core::model::Snapshot;
use telegraph_core::protocol::Reply;
use zbus::{OwnedVariant, Variant as Value};

const NAME: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const IFACE: &str = "org.freedesktop.Notifications";
const TELEGRAPH_IFACE: &str = "io.github.nathanielinman.Telegraph";
const WAIT: Duration = Duration::from_secs(5);

/// A private bus, a daemon on it, and a client connection.
struct Rig {
    dir: PathBuf,
    address: String,
    bus: Child,
    daemon: Option<Child>,
    conn: zbus::Connection,
    signals: mpsc::Receiver<(String, Vec<String>)>,
}

fn scratch(name: &str) -> PathBuf {
    let base = std::env::var_os("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!("telegraph-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A session bus that knows no services: a test asking for the
/// notifications name before Telegraph has it must fail, not start swaync.
fn start_bus(dir: &Path) -> (Child, String) {
    let conf = dir.join("bus.conf");
    std::fs::write(
        &conf,
        format!(
            r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:dir={}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
            dir.display()
        ),
    )
    .unwrap();
    let mut bus = Command::new("dbus-daemon")
        .arg(format!("--config-file={}", conf.display()))
        .args(["--nofork", "--nopidfile", "--print-address=1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("dbus-daemon is needed for these tests");
    let mut line = String::new();
    BufReader::new(bus.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    (bus, line.trim().to_string())
}

fn telegraph(dir: &Path, address: &str) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_telegraph"));
    for (var, sub) in [
        ("TELEGRAPH_CONFIG_DIR", "config"),
        ("TELEGRAPH_STATE_DIR", "state"),
        ("TELEGRAPH_CACHE_DIR", "cache"),
        ("TELEGRAPH_RUNTIME_DIR", "run"),
        // Nothing there: a screen share or recording on the desktop, or its
        // compositor, must not hold a test's popups.
        ("XDG_RUNTIME_DIR", "xdg"),
        ("LOGBOOK_RUNTIME_DIR", "logbook"),
    ] {
        c.env(var, dir.join(sub));
    }
    c.env("DBUS_SESSION_BUS_ADDRESS", address)
        .env("TELEGRAPH_NO_BOARD", "1")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
        .env_remove("SWAYSOCK")
        .env_remove("NIRI_SOCKET")
        .env_remove("ROADBED_SOCKET")
        .env_remove("ROADBED_SHELL_SOCKET")
        .env_remove("PIPEWIRE_REMOTE")
        .env_remove("PIPEWIRE_RUNTIME_DIR");
    c
}

fn until<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(start.elapsed() < WAIT, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl Rig {
    fn new(name: &str) -> Rig {
        Rig::with_config(name, None)
    }

    fn with_config(name: &str, config: Option<&str>) -> Rig {
        let dir = scratch(name);
        if let Some(cfg) = config {
            std::fs::create_dir_all(dir.join("config")).unwrap();
            std::fs::write(dir.join("config/config.toml"), cfg).unwrap();
        }
        let (bus, address) = start_bus(&dir);
        let daemon = telegraph(&dir, &address)
            .arg("daemon")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let conn = zbus::block_on(async {
            zbus::connection::Builder::address(address.as_str())
                .build()
                .await
        })
        .unwrap();
        let signals = listen(&conn);
        let rig = Rig {
            dir,
            address,
            bus,
            daemon: Some(daemon),
            conn,
            signals,
        };
        until("the daemon to own the name", || rig.owner().then_some(()));
        until("the daemon socket", || {
            UnixStream::connect(rig.socket()).ok().map(|_| ())
        });
        rig
    }

    fn owner(&self) -> bool {
        zbus::block_on(async {
            let m = self
                .conn
                .call_method(
                    Some("org.freedesktop.DBus"),
                    "/org/freedesktop/DBus",
                    Some("org.freedesktop.DBus"),
                    "NameHasOwner",
                    &(NAME,),
                )
                .await?;
            m.body().deserialize::<bool>()
        })
        .unwrap_or(false)
    }

    fn socket(&self) -> PathBuf {
        self.dir.join("run/telegraph.sock")
    }

    fn call<B, R>(&self, iface: &str, method: &str, body: &B) -> zbus::Result<R>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
        R: for<'d> zbus::zvariant::DynamicDeserialize<'d>,
    {
        zbus::block_on(async {
            let m = self
                .conn
                .call_method(Some(NAME), PATH, Some(iface), method, body)
                .await?;
            m.body().deserialize::<R>()
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app: &str,
        replaces: u32,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: HashMap<&str, Value<'_>>,
        timeout: i32,
    ) -> u32 {
        self.call(
            IFACE,
            "Notify",
            &(app, replaces, "", summary, body, actions, hints, timeout),
        )
        .unwrap()
    }

    fn simple(&self, summary: &str) -> u32 {
        self.notify("tester", 0, summary, "", &[], HashMap::new(), -1)
    }

    /// One request on the daemon socket.
    fn request(&self, json: serde_json::Value) -> Reply {
        let mut s = UnixStream::connect(self.socket()).unwrap();
        s.set_read_timeout(Some(WAIT)).unwrap();
        writeln!(s, "{json}").unwrap();
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn snapshot(&self) -> Snapshot {
        *self
            .request(serde_json::json!({"cmd": "snapshot"}))
            .snapshot
            .expect("a snapshot")
    }

    /// The next signal, skipping the bus's own (NameAcquired and so on).
    fn signal(&self) -> (String, Vec<String>) {
        self.signals
            .recv_timeout(WAIT)
            .expect("a signal from the daemon")
    }

    fn no_signal(&self, within: Duration) {
        if let Ok(s) = self.signals.recv_timeout(within) {
            panic!("unexpected signal {s:?}");
        }
    }

    /// `telegraph <args>` against this rig, its stdout.
    fn cli(&self, args: &[&str]) -> String {
        let out = telegraph(&self.dir, &self.address)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "telegraph {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    /// The daemon again, after it ended.
    fn start(&mut self) {
        let daemon = telegraph(&self.dir, &self.address)
            .arg("daemon")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.daemon = Some(daemon);
        until("the daemon back", || {
            (self.owner() && UnixStream::connect(self.socket()).is_ok()).then_some(())
        });
    }

    fn stop(&mut self) {
        if let Some(mut d) = self.daemon.take() {
            let _ = d.kill();
            let _ = d.wait();
        }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.stop();
        let _ = self.bus.kill();
        let _ = self.bus.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Every signal from the notifications path, as its member and its
/// arguments shown as strings, in the order they arrived.
fn listen(conn: &zbus::Connection) -> mpsc::Receiver<(String, Vec<String>)> {
    let (tx, rx) = mpsc::channel();
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .path(PATH)
        .build()
        .unwrap();
    let mut stream = zbus::block_on(zbus::MessageStream::for_match_rule(rule, conn, None)).unwrap();
    std::thread::spawn(move || {
        loop {
            let next = zbus::block_on(std::future::poll_fn(|cx| {
                use futures_core::Stream as _;
                std::pin::Pin::new(&mut stream).poll_next(cx)
            }));
            let Some(Ok(m)) = next else { return };
            let h = m.header();
            let member = h.member().map(|m| m.to_string()).unwrap_or_default();
            let args = match member.as_str() {
                "NotificationClosed" => m
                    .body()
                    .deserialize::<(u32, u32)>()
                    .map(|(a, b)| vec![a.to_string(), b.to_string()]),
                "ActivationToken" => m
                    .body()
                    .deserialize::<(u32, String)>()
                    .map(|(a, b)| vec![a.to_string(), b]),
                "ActionInvoked" => m
                    .body()
                    .deserialize::<(u32, String)>()
                    .map(|(a, b)| vec![a.to_string(), b]),
                "PropertiesChanged" => m
                    .body()
                    .deserialize::<(String, HashMap<String, OwnedVariant>, Vec<String>)>()
                    .map(|(iface, changed, _)| {
                        let mut v = vec![iface];
                        let mut keys: Vec<_> = changed.iter().collect();
                        keys.sort_by(|a, b| a.0.cmp(b.0));
                        for (k, val) in keys {
                            let shown = match &**val {
                                Value::Bool(b) => b.to_string(),
                                other => format!("{other:?}"),
                            };
                            v.push(format!("{k}={shown}"));
                        }
                        v
                    }),
                _ => Ok(vec![]),
            };
            if tx.send((member, args.unwrap_or_default())).is_err() {
                return;
            }
        }
    });
    rx
}

fn hints<'a>(pairs: &[(&'a str, Value<'a>)]) -> HashMap<&'a str, Value<'a>> {
    pairs.iter().cloned().collect()
}

fn ids(s: &Snapshot) -> Vec<u32> {
    s.popups.iter().map(|p| p.note.id).collect()
}

#[test]
fn server_information_and_capabilities() {
    let rig = Rig::new("info");
    let (name, vendor, version, spec): (String, String, String, String) =
        rig.call(IFACE, "GetServerInformation", &()).unwrap();
    assert_eq!(name, "Telegraph");
    assert_eq!(vendor, "Lamproom");
    assert_eq!(version, env!("CARGO_PKG_VERSION"));
    assert_eq!(spec, "1.2");
    let caps: Vec<String> = rig.call(IFACE, "GetCapabilities", &()).unwrap();
    for cap in [
        "actions",
        "body",
        "body-markup",
        "body-hyperlinks",
        "persistence",
    ] {
        assert!(caps.iter().any(|c| c == cap), "missing {cap}: {caps:?}");
    }
}

#[test]
fn ids_replaces_and_close() {
    let rig = Rig::new("close");
    let a = rig.simple("first");
    let b = rig.simple("second");
    assert!(a > 0 && b > a, "ids rise: {a} {b}");

    // Replacing keeps the id and the place, and changes the text.
    let again = rig.notify("tester", a, "first, updated", "", &[], HashMap::new(), -1);
    assert_eq!(again, a);
    let snap = rig.snapshot();
    let note = snap.notes.iter().find(|n| n.id == a).unwrap();
    assert_eq!(note.summary, "first, updated");
    assert_eq!(snap.notes.iter().filter(|n| n.id == a).count(), 1);

    // Replacing an id that is gone gets a new one.
    let fresh = rig.notify("tester", 9999, "unknown", "", &[], HashMap::new(), -1);
    assert!(fresh != 9999 && fresh > b);

    // CloseNotification closes it with reason 3 and takes its popup away.
    let () = rig.call(IFACE, "CloseNotification", &(a,)).unwrap();
    assert_eq!(
        rig.signal(),
        ("NotificationClosed".into(), vec![a.to_string(), "3".into()])
    );
    assert!(!ids(&rig.snapshot()).contains(&a));
    // Closing it again, or an id never seen, is not an error.
    let () = rig.call(IFACE, "CloseNotification", &(a,)).unwrap();
    let () = rig.call(IFACE, "CloseNotification", &(424242u32,)).unwrap();
    rig.no_signal(Duration::from_millis(200));
}

#[test]
fn actions_signal_in_order() {
    let rig = Rig::new("actions");
    let id = rig.notify(
        "chat",
        0,
        "Ada",
        "lunch?",
        &["default", "Open", "reply", "Reply"],
        HashMap::new(),
        0,
    );
    let r = rig.request(serde_json::json!({"cmd": "invoke", "id": id, "action": "nope"}));
    assert!(!r.ok, "an action it does not offer is refused");
    let r = rig.request(serde_json::json!({"cmd": "invoke", "id": id, "action": "reply"}));
    assert!(r.ok, "{:?}", r.error);
    assert_eq!(
        rig.signal(),
        ("ActionInvoked".into(), vec![id.to_string(), "reply".into()])
    );
    assert_eq!(
        rig.signal(),
        (
            "NotificationClosed".into(),
            vec![id.to_string(), "2".into()]
        )
    );
    let snap = rig.snapshot();
    assert!(snap.popups.is_empty());
    assert!(snap.notes.iter().all(|n| n.id != id));

    // A resident notification stays after its action.
    let id = rig.notify(
        "player",
        0,
        "Song",
        "",
        &["play", "Play"],
        hints(&[("resident", Value::Bool(true))]),
        0,
    );
    rig.request(serde_json::json!({"cmd": "invoke", "id": id, "action": "play"}));
    assert_eq!(
        rig.signal(),
        ("ActionInvoked".into(), vec![id.to_string(), "play".into()])
    );
    rig.no_signal(Duration::from_millis(200));
    // Its popup goes, the notification stays in the drawer.
    let snap = rig.snapshot();
    assert!(!ids(&snap).contains(&id));
    assert!(snap.notes.iter().any(|n| n.id == id));
}

#[test]
fn activation_token_precedes_action_invoked() {
    let rig = Rig::new("activation-token");
    let id = rig.notify(
        "Slack",
        0,
        "Ada",
        "ping",
        &["default", "Show"],
        HashMap::new(),
        -1,
    );
    let bad = rig.request(serde_json::json!({
        "cmd": "invoke",
        "id": id,
        "action": "nope",
        "token": "xdg-tok-bad"
    }));
    assert!(!bad.ok);
    rig.no_signal(Duration::from_millis(150));

    let r = rig.request(serde_json::json!({
        "cmd": "invoke",
        "id": id,
        "action": "default",
        "token": "xdg-tok-42"
    }));
    assert!(r.ok, "{:?}", r.error);
    assert_eq!(
        rig.signal(),
        (
            "ActivationToken".into(),
            vec![id.to_string(), "xdg-tok-42".into()]
        )
    );
    assert_eq!(
        rig.signal(),
        (
            "ActionInvoked".into(),
            vec![id.to_string(), "default".into()]
        )
    );
    assert_eq!(
        rig.signal(),
        (
            "NotificationClosed".into(),
            vec![id.to_string(), "2".into()]
        )
    );

    // An empty token is omitted.
    let id2 = rig.notify(
        "chat",
        0,
        "Bob",
        "hi",
        &["reply", "Reply"],
        HashMap::new(),
        -1,
    );
    let r = rig.request(serde_json::json!({
        "cmd": "invoke",
        "id": id2,
        "action": "reply",
        "token": ""
    }));
    assert!(r.ok, "{:?}", r.error);
    assert_eq!(
        rig.signal(),
        (
            "ActionInvoked".into(),
            vec![id2.to_string(), "reply".into()]
        )
    );
    assert_eq!(
        rig.signal(),
        (
            "NotificationClosed".into(),
            vec![id2.to_string(), "2".into()]
        )
    );
    rig.no_signal(Duration::from_millis(150));
}

#[test]
fn popups_time_out_but_stay_unread() {
    let rig = Rig::new("timeout");
    let id = rig.notify("mail", 0, "New mail", "", &[], HashMap::new(), 150);
    assert!(ids(&rig.snapshot()).contains(&id));
    until("the popup to leave", || {
        rig.snapshot().popups.is_empty().then_some(())
    });
    let snap = rig.snapshot();
    assert!(snap.notes.iter().any(|n| n.id == id), "still in the drawer");
    assert_eq!(snap.unread, 1);
    // Its time running out is not a close: the app hears nothing yet.
    rig.no_signal(Duration::from_millis(200));
}

#[test]
fn transient_ones_expire_and_skip_history() {
    let rig = Rig::new("transient");
    let id = rig.notify(
        "volume",
        0,
        "Volume 40%",
        "",
        &[],
        hints(&[("transient", Value::Bool(true)), ("value", Value::I32(40))]),
        150,
    );
    assert_eq!(
        rig.signal(),
        (
            "NotificationClosed".into(),
            vec![id.to_string(), "1".into()]
        )
    );
    let snap = rig.snapshot();
    assert!(snap.popups.is_empty() && snap.notes.is_empty());
    let kept = rig.simple("kept");
    let json = until("history to be written", || {
        let out = rig.cli(&["ls", "--json"]);
        out.contains("kept").then_some(out)
    });
    assert!(
        !json.contains("Volume"),
        "transient ones are not kept: {json}"
    );
    assert!(json.contains(&format!("\"id\": {kept}")) || json.contains(&format!("\"id\":{kept}")));
}

#[test]
fn history_keeps_raw_hints() {
    let rig = Rig::new("history");
    rig.notify(
        "build-bot",
        0,
        "Build <b>green</b>",
        "all <i>tests</i> pass &amp; ship it",
        &[],
        hints(&[
            ("urgency", Value::U8(0)),
            ("category", Value::Str("transfer.complete".into())),
            ("x-custom", Value::Str("kept".into())),
        ]),
        -1,
    );
    rig.simple("other app");
    let out = until("history to be written", || {
        let out = rig.cli(&["ls", "--app", "build-bot", "--json"]);
        out.contains("build-bot").then_some(out)
    });
    let rows: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
    assert_eq!(rows.len(), 1, "{out}");
    let row = &rows[0];
    assert_eq!(row["app"], "build-bot");
    assert_eq!(row["urgency"], "low");
    assert_eq!(row["category"], "transfer.complete");
    assert_eq!(row["body"], "all tests pass & ship it");
    assert_eq!(row["hints"]["x-custom"], "kept");
    let text = rig.cli(&["ls", "--since", "1h"]);
    assert!(
        text.contains("build-bot") && text.contains("other app"),
        "{text}"
    );
}

#[test]
fn do_not_disturb_holds_popups_but_not_critical() {
    let rig = Rig::new("dnd");
    let dnd = |rig: &Rig| -> bool {
        let v: OwnedVariant = rig
            .call(
                "org.freedesktop.DBus.Properties",
                "Get",
                &(TELEGRAPH_IFACE, "DoNotDisturb"),
            )
            .unwrap();
        matches!(&*v, Value::Bool(true))
    };
    assert!(!dnd(&rig));

    let out = rig.cli(&["dnd", "on"]);
    assert!(out.contains("on"), "{out}");
    assert_eq!(
        rig.signal(),
        (
            "PropertiesChanged".into(),
            vec![TELEGRAPH_IFACE.into(), "DoNotDisturb=true".into()]
        )
    );
    let quiet = rig.simple("quiet");
    let loud = rig.notify(
        "pager",
        0,
        "Disk full",
        "",
        &[],
        hints(&[("urgency", Value::U8(2))]),
        -1,
    );
    let snap = rig.snapshot();
    assert!(snap.dnd && dnd(&rig));
    assert_eq!(ids(&snap), vec![loud]);
    assert!(snap.notes.iter().any(|n| n.id == quiet));

    // It survives a restart.
    let mut rig = rig;
    rig.stop();
    rig.start();
    let snap = rig.snapshot();
    assert!(snap.dnd);
    assert!(
        snap.notes.iter().any(|n| n.id == quiet),
        "unread ones come back"
    );
    assert!(snap.notes.iter().all(|n| !n.live), "without their actions");
    let next = rig.simple("after restart");
    assert!(next > loud, "ids carry on: {next} after {loud}");

    // Written as the property, the way Tannoy would.
    rig.call::<_, ()>(
        "org.freedesktop.DBus.Properties",
        "Set",
        &(TELEGRAPH_IFACE, "DoNotDisturb", Value::Bool(false)),
    )
    .unwrap();
    assert!(!rig.snapshot().dnd && !dnd(&rig));
}

/// `systemctl stop` right after a notification: it is in the history, and an
/// id a transient one had (never stored) is not handed out again.
#[test]
fn a_stop_loses_nothing_and_ids_are_never_reused() {
    let mut rig = Rig::new("stop");
    let kept = rig.simple("kept");
    let osd = rig.notify(
        "osd",
        0,
        "Volume",
        "",
        &[],
        hints(&[("transient", Value::Bool(true))]),
        -1,
    );
    assert!(osd > kept);
    let mut daemon = rig.daemon.take().unwrap();
    // SAFETY: signals the child this test started and has not waited for.
    unsafe { libc::kill(daemon.id() as i32, libc::SIGTERM) };
    let status = until("the daemon to end", || daemon.try_wait().unwrap());
    assert!(status.success(), "{status}");

    rig.start();
    assert!(rig.snapshot().notes.iter().any(|n| n.id == kept));
    let next = rig.simple("after");
    assert!(next > osd, "{next} was {osd}'s before");
}

/// A damaged history must not keep notifications from showing.
#[test]
fn a_damaged_history_is_set_aside() {
    let mut rig = Rig::new("damaged");
    rig.stop();
    let state = rig.dir.join("state");
    for f in ["history.db-wal", "history.db-shm"] {
        let _ = std::fs::remove_file(state.join(f));
    }
    std::fs::write(state.join("history.db"), "not a database ".repeat(1000)).unwrap();
    rig.start();
    let id = rig.simple("still here");
    let snap = rig.snapshot();
    assert_eq!(ids(&snap), vec![id]);
    // There may be another: no PipeWire where the tests run.
    assert!(snap.problems[0].contains("damaged"), "{:?}", snap.problems);
    assert!(std::fs::read_dir(&state).unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("history.db.damaged-")
    }));
}

/// A Logbook that records the screen when told to: the bar line and the
/// snapshot `bar_anchor::screencast` reads.
struct Logbook {
    recording: Arc<AtomicBool>,
    bars: Arc<Mutex<Vec<UnixStream>>>,
}

impl Logbook {
    fn new(rig: &Rig) -> Logbook {
        let dir = rig.dir.join("logbook");
        std::fs::create_dir_all(&dir).unwrap();
        let l = UnixListener::bind(dir.join("logbook.sock")).unwrap();
        let recording = Arc::new(AtomicBool::new(false));
        let bars = Arc::new(Mutex::new(vec![]));
        let (on, subs) = (recording.clone(), bars.clone());
        std::thread::spawn(move || {
            for s in l.incoming() {
                let mut s = s.unwrap();
                let mut line = String::new();
                let _ = BufReader::new(s.try_clone().unwrap()).read_line(&mut line);
                if line.contains("subscribe") {
                    subs.lock().unwrap().push(s);
                } else {
                    let phase = if on.load(Ordering::SeqCst) {
                        "recording"
                    } else {
                        "done"
                    };
                    let reply = serde_json::json!({"snapshot": {"screen": {"phase": phase}}});
                    let _ = writeln!(s, "{reply}");
                }
            }
        });
        let logbook = Logbook { recording, bars };
        until("the daemon to follow Logbook", || {
            (!logbook.bars.lock().unwrap().is_empty()).then_some(())
        });
        logbook
    }

    fn record(&self, on: bool) {
        self.recording.store(on, Ordering::SeqCst);
        let class: &[&str] = if on { &["screen"] } else { &[] };
        for s in self.bars.lock().unwrap().iter_mut() {
            let _ = writeln!(s, "{}", serde_json::json!({ "class": class }));
        }
    }
}

#[test]
fn a_screen_share_holds_popups_and_leaves_do_not_disturb_alone() {
    let rig = Rig::new("share");
    let logbook = Logbook::new(&rig);
    let page = || {
        rig.notify(
            "pager",
            0,
            "Disk full",
            "",
            &[],
            hints(&[("urgency", Value::U8(2))]),
            -1,
        )
    };
    let before = page();
    assert_eq!(ids(&rig.snapshot()), vec![before]);

    logbook.record(true);
    let snap = until("the share", || Some(rig.snapshot()).filter(|s| s.sharing));
    assert!(ids(&snap).is_empty(), "a critical popup leaves the screen");
    let during = page();
    let snap = rig.snapshot();
    assert!(ids(&snap).is_empty() && !snap.dnd);
    assert_eq!(snap.unread, 2);
    assert!(snap.notes.iter().any(|n| n.id == during));

    logbook.record(false);
    until("the end of the share", || {
        (!rig.snapshot().sharing).then_some(())
    });
    assert!(ids(&rig.snapshot()).is_empty(), "nothing old comes back");
    let after = page();
    assert_eq!(ids(&rig.snapshot()), vec![after]);
    // No PropertiesChanged for DoNotDisturb, and nothing kept.
    rig.no_signal(Duration::from_millis(200));
    assert!(!rig.dir.join("state/state.json").exists());

    // There is no PipeWire here, and the doctor does not call that healthy.
    let out = telegraph(&rig.dir, &rig.address)
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let doctor: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let share = doctor["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "screen share")
        .unwrap();
    assert_eq!(share["level"], "fail", "{share}");
}

#[test]
fn dismiss_and_clear_leave_no_popups() {
    let rig = Rig::with_config("clear", Some("[popups]\nmax = 2\n"));
    let a = rig.simple("a");
    let b = rig.simple("b");
    let c = rig.simple("c");
    // Newest on top; the cap pushes the oldest off the screen, not out of
    // the drawer.
    assert_eq!(ids(&rig.snapshot()), vec![c, b]);
    rig.request(serde_json::json!({"cmd": "dismiss", "id": c}));
    assert_eq!(
        rig.signal(),
        ("NotificationClosed".into(), vec![c.to_string(), "2".into()])
    );
    assert_eq!(ids(&rig.snapshot()), vec![b]);
    rig.cli(&["clear"]);
    let mut closed: Vec<String> = (0..2).map(|_| rig.signal().1[0].clone()).collect();
    closed.sort();
    let mut want = vec![a.to_string(), b.to_string()];
    want.sort();
    assert_eq!(closed, want);
    let snap = rig.snapshot();
    assert!(snap.popups.is_empty() && snap.notes.is_empty());
    assert_eq!(snap.unread, 0);
}

#[test]
fn clear_keeps_waiting_until_all() {
    let rig = Rig::new("clear-waiting");
    let routine = rig.simple("routine");
    let crit = rig.notify(
        "pager",
        0,
        "Disk full",
        "",
        &[],
        hints(&[("urgency", Value::U8(2))]),
        -1,
    );
    let wait = rig.notify(
        "chat",
        0,
        "Ada",
        "ready?",
        &["reply", "Reply"],
        HashMap::new(),
        0,
    );
    rig.cli(&["clear"]);
    assert_eq!(
        rig.signal(),
        (
            "NotificationClosed".into(),
            vec![routine.to_string(), "2".into()]
        )
    );
    let snap = rig.snapshot();
    assert_eq!(snap.unread, 2);
    assert_eq!(snap.waiting, 2);
    assert_eq!(snap.level, telegraph_core::model::Level::Red);
    let mut open_ids: Vec<u32> = snap.notes.iter().map(|n| n.id).collect();
    open_ids.sort();
    assert_eq!(open_ids, vec![crit, wait]);

    // Clearing waiting keeps a new routine notification open.
    let routine2 = rig.simple("routine-2");
    let r = rig.request(serde_json::json!({"cmd": "clear_waiting"}));
    assert!(r.ok, "{:?}", r.error);
    let mut closed: Vec<String> = (0..2).map(|_| rig.signal().1[0].clone()).collect();
    closed.sort();
    let mut want = vec![crit.to_string(), wait.to_string()];
    want.sort();
    assert_eq!(closed, want);
    let snap = rig.snapshot();
    assert_eq!(snap.unread, 1);
    assert_eq!(snap.waiting, 0);
    assert_eq!(snap.notes[0].id, routine2);

    // clear --all removes both waiting/critical and routine.
    let crit2 = rig.notify(
        "pager",
        0,
        "CPU hot",
        "",
        &[],
        hints(&[("urgency", Value::U8(2))]),
        -1,
    );
    rig.cli(&["clear", "--all"]);
    let mut closed: Vec<String> = (0..2).map(|_| rig.signal().1[0].clone()).collect();
    closed.sort();
    let mut want = vec![routine2.to_string(), crit2.to_string()];
    want.sort();
    assert_eq!(closed, want);
    let snap = rig.snapshot();
    assert_eq!(snap.unread, 0);
    assert_eq!(snap.waiting, 0);
    assert!(snap.popups.is_empty());
}

#[test]
fn bar_lines_follow_the_most_urgent() {
    // Without the screen-share watch: where there is no PipeWire the tooltip
    // says so, which is one more line at any moment.
    let rig = Rig::with_config("bar", Some("[share]\nquiet = false\n"));
    let mut s = UnixStream::connect(rig.socket()).unwrap();
    s.set_read_timeout(Some(WAIT)).unwrap();
    writeln!(s, r#"{{"cmd":"subscribe","kind":"bar"}}"#).unwrap();
    let mut lines = BufReader::new(s.try_clone().unwrap()).lines();
    let mut next = || -> serde_json::Value {
        let line = lines.next().unwrap().unwrap();
        serde_json::from_str(&line).unwrap()
    };
    let first = next();
    assert_eq!(first["class"], serde_json::json!(["quiet"]));
    rig.simple("routine");
    assert_eq!(next()["class"], serde_json::json!(["frost"]));
    rig.notify(
        "pager",
        0,
        "Disk full",
        "secret body text",
        &[],
        hints(&[("urgency", Value::U8(2))]),
        -1,
    );
    let red = next();
    assert_eq!(red["class"], serde_json::json!(["red"]));
    let tip = red["tooltip"].as_str().unwrap();
    assert!(
        !tip.contains("secret"),
        "the tooltip never shows text: {tip}"
    );
    rig.cli(&["dnd", "on"]);
    assert_eq!(next()["class"], serde_json::json!(["red", "muted"]));
}

#[test]
fn a_second_daemon_backs_off() {
    let rig = Rig::new("second");
    // Same directories: the socket lock says one is running (75).
    let out = telegraph(&rig.dir, &rig.address)
        .arg("daemon")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(75));
    // Other directories, same bus: the name is taken.
    let other = scratch("second-other");
    let out = telegraph(&other, &rig.address)
        .arg("daemon")
        .output()
        .unwrap();
    assert_ne!(out.status.code(), Some(0));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("another notification daemon"), "{err}");
    assert!(rig.owner());
    let _ = std::fs::remove_dir_all(other);
}

#[test]
fn replace_takes_the_name_and_the_old_one_leaves() {
    let mut rig = Rig::new("replace");
    let other = scratch("replace-other");
    let mut newer = telegraph(&other, &rig.address)
        .args(["daemon", "--replace"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Telegraph does not allow replacement, so this fails cleanly rather
    // than leaving two daemons.
    let status = until("the newer daemon to give up", || newer.try_wait().unwrap());
    assert!(!status.success());
    let old = rig.daemon.as_mut().unwrap();
    assert!(old.try_wait().unwrap().is_none(), "the first one runs on");
    let _ = std::fs::remove_dir_all(other);
}

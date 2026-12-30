//! Command-line entry points.

use anyhow::{Result, anyhow};
use std::io::Write;
use std::time::Duration;
use telegraph_core::config::Config;
use telegraph_core::protocol::{Request, Session, ShareHealth, SubKind};
use telegraph_core::store::{Query, Store};
use telegraph_core::{now_ms, paths};

pub const HELP: &str = "\
telegraph: notifications for waybar, with a lamp, popups and a drawer

Usage:
  telegraph toggle [--center]       open or close the drawer from the clicked lamp
  telegraph show [--center] | hide  open or close the drawer
  telegraph dnd [on|off|toggle]     do not disturb (no argument: whether it is on)
  telegraph ls [--app NAME] [--since SPAN] [--unread] [--limit N] [--json]
                                    the history, newest first; SPAN is 45s, 30m,
                                    2h, 1d or 2w
  telegraph clear [--all]           dismiss routine unread notifications (--all includes waiting/critical)
  telegraph status [--json]         unread counts and do not disturb
  telegraph doctor [--json]         check config, daemon and screen-share watch
  telegraph bar                     the waybar module (prints JSON lines)
  telegraph daemon [--replace]      run the daemon in the foreground
  telegraph restart                 restart the daemon and the drawer
  telegraph --version

Config: ~/.config/telegraph/config.toml
History: ~/.local/state/telegraph/history.db
";

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

/// The value after `--name` (or in `--name=value`).
fn option<'a>(args: &'a [String], name: &str) -> Result<Option<&'a str>> {
    for (i, a) in args.iter().enumerate() {
        if a == name {
            return args
                .get(i + 1)
                .map(|v| Some(v.as_str()))
                .ok_or_else(|| anyhow!("{name} needs a value"));
        }
        if let Some(v) = a.strip_prefix(name).and_then(|r| r.strip_prefix('=')) {
            return Ok(Some(v));
        }
    }
    Ok(None)
}

pub fn run(args: &[String]) -> Result<i32> {
    let rest = args.get(1..).unwrap_or(&[]);
    match args.first().map(String::as_str) {
        None | Some("help" | "-h" | "--help") => {
            print!("{HELP}");
            Ok(0)
        }
        Some("-V" | "--version" | "version") => {
            println!("telegraph {}", telegraph_core::version());
            Ok(0)
        }
        Some("daemon") => crate::daemon::run(flag(rest, "--replace")),
        Some("restart") => restart(),
        Some("bar") => bar(),
        Some(cmd @ ("toggle" | "show")) => open(cmd == "toggle", rest),
        Some("hide") => {
            if telegraph_core::transport::daemon_alive() {
                send(&Request::Hide)?;
            }
            Ok(0)
        }
        Some("dnd") => dnd(rest.first().map(String::as_str)),
        Some("clear") => {
            if let Some(other) = rest.iter().find(|a| a.as_str() != "--all") {
                return Err(anyhow!("usage: telegraph clear [--all], not `{other}`"));
            }
            let req = if flag(rest, "--all") {
                Request::ClearAll
            } else {
                Request::ClearRoutine
            };
            send(&req)?;
            Ok(0)
        }
        Some("ls" | "list") => ls(rest),
        Some("status") => status(flag(rest, "--json")),
        Some("doctor") => doctor(flag(rest, "--json")),
        Some(other) => Err(anyhow!(
            "unknown command `{other}` (try `telegraph --help`)"
        )),
    }
}

fn send(req: &Request) -> Result<telegraph_core::protocol::Reply> {
    let r = telegraph_core::protocol::request(req)?;
    match r.error {
        Some(e) => Err(anyhow!(e)),
        None => Ok(r),
    }
}

fn dnd(arg: Option<&str>) -> Result<i32> {
    let on = match arg {
        None => {
            let s = send(&Request::Snapshot)?.snapshot.unwrap_or_default();
            println!("{}", if s.dnd { "on" } else { "off" });
            return Ok(0);
        }
        Some("on") => Some(true),
        Some("off") => Some(false),
        Some("toggle") => None,
        Some(other) => {
            return Err(anyhow!(
                "usage: telegraph dnd [on|off|toggle], not `{other}`"
            ));
        }
    };
    let r = send(&Request::Dnd { on })?;
    println!(
        "do not disturb is {}",
        if r.dnd == Some(true) { "on" } else { "off" }
    );
    Ok(0)
}

/// `telegraph ls`: reads the history file itself, so it works while the
/// daemon is down and never waits on it.
fn ls(args: &[String]) -> Result<i32> {
    let json = flag(args, "--json");
    let since = match option(args, "--since")? {
        Some(s) => Some(
            now_ms().saturating_sub(
                telegraph_core::time::parse_span(s)
                    .ok_or_else(|| anyhow!("`{s}` is not a span such as 30m, 2h or 1d"))?,
            ),
        ),
        None => None,
    };
    let limit = match option(args, "--limit")? {
        Some(n) => n
            .parse()
            .map_err(|_| anyhow!("--limit takes a number, not `{n}`"))?,
        None if json => 100,
        None => 30,
    };
    let q = Query {
        app: option(args, "--app")?.map(String::from),
        since,
        text: None,
        state: flag(args, "--unread").then_some(telegraph_core::model::State::Unread),
        limit,
    };
    let records = match Store::open_read(&paths::db_file())? {
        Some(store) => store.query(&q)?,
        None => vec![],
    };
    let mut out = std::io::stdout().lock();
    if json {
        let list: Vec<serde_json::Value> = records
            .iter()
            .map(|r| {
                let n = &r.note;
                serde_json::json!({
                    "id": n.id,
                    "app": n.app_name(),
                    "summary": n.summary,
                    "body": n.text(),
                    "markup": n.body,
                    "urgency": n.urgency.as_str(),
                    "state": n.state.as_str(),
                    "time": telegraph_core::time::rfc3339(n.at),
                    "at": n.at,
                    "updated": n.updated,
                    "actions": n.actions,
                    "category": n.category,
                    "desktop_entry": n.desktop_entry,
                    "icon": n.icon,
                    "image": n.image,
                    "progress": n.progress,
                    "hints": r.hints,
                })
            })
            .collect();
        writeln!(out, "{}", serde_json::to_string_pretty(&list)?)?;
        return Ok(0);
    }
    if records.is_empty() {
        writeln!(out, "No notifications.")?;
        return Ok(0);
    }
    let now = now_ms();
    for r in &records {
        let n = &r.note;
        let mark = match n.state {
            telegraph_core::model::State::Unread => "\u{25cf}",
            _ => " ",
        };
        let body = n.text();
        let body = body.lines().next().unwrap_or_default();
        let sep = if body.is_empty() { "" } else { " \u{b7} " };
        writeln!(
            out,
            "{mark} {:<17} {:<14} {}{sep}{body}",
            telegraph_core::time::stamp(now, n.at),
            n.app_name(),
            n.summary
        )?;
    }
    Ok(0)
}

fn status(json: bool) -> Result<i32> {
    let s = match send(&Request::Snapshot) {
        Ok(r) => r.snapshot.unwrap_or_default(),
        Err(_) if !telegraph_core::transport::daemon_alive() => {
            if json {
                println!("null");
            } else {
                println!("The Telegraph daemon is not running.");
            }
            return Ok(1);
        }
        Err(e) => return Err(e),
    };
    if json {
        let v = serde_json::json!({
            "dnd": s.dnd,
            "sharing": s.sharing,
            "level": s.level.as_str(),
            "unread": s.unread,
            "needs_you": s.needs_you,
            "waiting": s.waiting,
            "popups": s.popups.len(),
        });
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(0);
    }
    println!("{:<15}{}", "lamp", s.level.as_str());
    println!("{:<15}{}", "unread", s.unread);
    println!("{:<15}{}", "need you", s.needs_you);
    println!("{:<15}{}", "waiting", s.waiting);
    println!("{:<15}{}", "on screen", s.popups.len());
    println!(
        "{:<15}{}",
        "do not disturb",
        if s.dnd { "on" } else { "off" }
    );
    if s.sharing {
        println!("{:<15}popups held", "screen share");
    }
    Ok(0)
}

/// The snapshot reply, once the share watch has heard from PipeWire or given
/// up on it: a daemon that has just started needs a moment.
fn settled_snapshot() -> Result<telegraph_core::protocol::Reply> {
    let mut tries = 0;
    loop {
        let r = send(&Request::Snapshot)?;
        let waiting = r
            .share
            .as_ref()
            .is_some_and(|s| s.enabled && !s.pipewire && s.error.is_none());
        if !waiting || tries >= 20 {
            return Ok(r);
        }
        tries += 1;
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// How well the daemon can see screen shares. Not seeing PipeWire is a
/// failure: popups would show in a share.
fn share_check(share: Option<&ShareHealth>) -> (&'static str, String) {
    let Some(s) = share else {
        return (
            "fail",
            "the running daemon does not say; run `telegraph restart`".into(),
        );
    };
    if !s.enabled {
        return ("info", "automatic quiet is off ([share] quiet)".into());
    }
    let now = if s.active() {
        format!("shared now ({}), popups held", s.sources.join(", "))
    } else {
        "not shared now".into()
    };
    let compositor = s
        .compositor
        .as_ref()
        .map(|c| format!("; {c}"))
        .unwrap_or_default();
    if s.pipewire {
        ("ok", format!("PipeWire connected; {now}{compositor}"))
    } else {
        let why = s.error.as_deref().unwrap_or("PipeWire has not answered");
        (
            "fail",
            format!("cannot see shares through PipeWire: {why}; {now}{compositor}"),
        )
    }
}

fn doctor(json: bool) -> Result<i32> {
    let mut checks = Vec::new();
    let cfg_path = paths::config_file();
    if cfg_path.exists() {
        let (_, err) = Config::load();
        match err {
            None => checks.push(("config", "ok", cfg_path.display().to_string())),
            Some(e) => checks.push(("config", "fail", e)),
        }
    } else {
        checks.push(("config", "info", "no config file, using defaults".into()));
    }
    if let Ok(ping) = send(&Request::Ping) {
        if ping.stale {
            checks.push((
                "version",
                "warn",
                "an upgrade replaced the running daemon's program; run `telegraph restart`".into(),
            ));
        }
        if let Some((level, detail)) = unit_check(&ping) {
            checks.push(("systemd", level, detail));
        }
        checks.push(match ping.board_error {
            Some(e) => ("popups", "fail", e),
            None => ("popups", "ok", "telegraph-board starts when needed".into()),
        });
        checks.push(match ping.history_error {
            Some(e) => ("history", "fail", e),
            None => ("history", "ok", paths::tilde(&paths::db_file())),
        });
    }
    match settled_snapshot() {
        Ok(r) => {
            let (level, detail) = share_check(r.share.as_deref());
            let s = r.snapshot.unwrap_or_default();
            checks.push((
                "daemon",
                "ok",
                format!(
                    "running (lamp={}, unread={}, dnd={})",
                    s.level.as_str(),
                    s.unread,
                    if s.dnd { "on" } else { "off" }
                ),
            ));
            checks.push(("screen share", level, detail));
        }
        Err(_) if !telegraph_core::transport::daemon_alive() => {
            checks.push(("daemon", "fail", "not running".into()));
        }
        Err(e) => checks.push(("daemon", "fail", format!("unreachable: {e}"))),
    }
    let ok = !checks.iter().any(|(_, lvl, _)| *lvl == "fail");
    if json {
        let items: Vec<_> = checks
            .iter()
            .map(|(n, l, d)| serde_json::json!({ "name": n, "level": l, "detail": d }))
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "ok": ok, "checks": items }))?
        );
    } else {
        for (n, l, d) in &checks {
            println!("{l:<4} {n}: {d}");
        }
    }
    Ok(if ok { 0 } else { 1 })
}

/// Asks the daemon to quit and waits until it is gone.
fn stop_daemon() -> bool {
    use std::io::{BufRead, BufReader};
    let Ok(mut s) =
        telegraph_core::transport::connect_to(&paths::socket_path(), Some(Duration::from_secs(2)))
    else {
        return true;
    };
    let line = serde_json::to_string(&Request::Quit).unwrap_or_default();
    if writeln!(s, "{line}").is_err() {
        return true;
    }
    let mut lines = BufReader::new(s).lines();
    let ok = match lines.next() {
        Some(Ok(reply)) => {
            serde_json::from_str::<telegraph_core::protocol::Reply>(&reply).is_ok_and(|r| r.ok)
        }
        _ => true,
    };
    ok && lines.all(|l| l.is_ok())
}

const UNIT: &str = "telegraph.service";

/// A development daemon (its own runtime folder) has nothing to do with the
/// installed unit, which must not be touched for it.
fn dev_build() -> bool {
    std::env::var_os("TELEGRAPH_RUNTIME_DIR").is_some_and(|d| !d.is_empty())
}

fn systemctl_quiet(verb: &str) -> bool {
    std::process::Command::new("systemctl")
        .args(["--user", "--quiet", verb, UNIT])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// systemd owns the daemon when its unit is enabled or running: clients then
/// ask systemd for it. One they started themselves would live in the bar's
/// cgroup, die with the bar and keep the unit from ever starting.
fn systemd_owns() -> bool {
    !dev_build() && (systemctl_quiet("is-enabled") || systemctl_quiet("is-active"))
}

/// `systemctl --user ACTION telegraph.service`, then waits until the daemon
/// answers.
fn systemctl_and_wait(action: &str) -> Result<()> {
    let ok = std::process::Command::new("systemctl")
        .args(["--user", action, UNIT])
        .status()?
        .success();
    if !ok {
        return Err(anyhow!("systemctl --user {action} {UNIT} failed"));
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(6);
    while std::time::Instant::now() < deadline {
        if daemon_answers() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(anyhow!(
        "{UNIT} did not answer; see journalctl --user -u {UNIT}"
    ))
}

/// Restarts the unit, first stopping a daemon that runs outside it: that one
/// holds the lock and the bus name, so the unit's would give up.
fn restart_unit() -> Result<()> {
    if !systemctl_quiet("is-active") && !stop_daemon() {
        return Err(anyhow!("the running daemon did not quit"));
    }
    systemctl_and_wait("restart")
}

fn restart() -> Result<i32> {
    if systemd_owns() {
        restart_unit()?;
        println!("telegraph: restarted {UNIT}");
        return Ok(0);
    }
    if telegraph_core::transport::daemon_alive() && !stop_daemon() {
        return Err(anyhow!("the running daemon did not quit"));
    }
    start_daemon()?;
    println!("telegraph: daemon restarted");
    Ok(0)
}

/// Starts the daemon when it is not running. One whose binary an upgrade
/// replaced is swapped for the new one first.
fn ensure_daemon() -> Result<()> {
    if telegraph_core::transport::daemon_alive() {
        let stale =
            telegraph_core::protocol::request_within(&Request::Ping, Duration::from_secs(1))
                .is_ok_and(|r| r.stale);
        if !stale {
            return Ok(());
        }
        if systemd_owns() {
            return restart_unit();
        }
        if !stop_daemon() {
            return Ok(());
        }
    } else if systemd_owns() {
        return systemctl_and_wait("start");
    }
    start_daemon()
}

/// Who runs the daemon, and whether it is the installed one: what `doctor`
/// says beyond "it answers".
fn unit_check(ping: &telegraph_core::protocol::Reply) -> Option<(&'static str, String)> {
    if dev_build() || !systemctl_quiet("is-enabled") {
        return None;
    }
    let main = std::process::Command::new("systemctl")
        .args(["--user", "show", "-p", "MainPID", "--value", UNIT])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok()?.trim().parse::<u32>().ok())?;
    Some(if Some(main) == ping.pid {
        ("ok", format!("{UNIT} runs the daemon"))
    } else {
        (
            "warn",
            format!(
                "{UNIT} is enabled, but the daemon runs outside it and will not come \
                 back by itself; run `telegraph restart`"
            ),
        )
    })
}

fn daemon_answers() -> bool {
    telegraph_core::protocol::request_within(&Request::Ping, Duration::from_millis(500)).is_ok()
}

/// Starts a daemon in its own session and waits until one answers.
fn start_daemon() -> Result<()> {
    use std::os::unix::process::CommandExt;
    let exe = paths::exe().ok_or_else(|| anyhow!("cannot find the telegraph binary"))?;
    let log = paths::daemon_log();
    let spawn = || -> Result<std::process::Child> {
        let out = paths::open_log(&log)?;
        let mut cmd = std::process::Command::new(&exe);
        cmd.arg("daemon")
            .stdin(std::process::Stdio::null())
            .stdout(out.try_clone()?)
            .stderr(out);
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        Ok(cmd.spawn()?)
    };
    let mut child = spawn()?;
    let mut tries = 0;
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    while std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        if daemon_answers() {
            std::thread::spawn(move || child.wait());
            return Ok(());
        }
        // Another daemon held the lock as it quit: try again, a few times.
        if let Ok(Some(status)) = child.try_wait() {
            tries += 1;
            if status.code() != Some(telegraph_core::transport::ALREADY_RUNNING) || tries > 3 {
                break;
            }
            child = spawn()?;
        }
    }
    Err(anyhow!("the daemon did not start; see {}", log.display()))
}

fn open(toggle: bool, args: &[String]) -> Result<i32> {
    let (cfg, _) = Config::load();
    // Ask the compositor first: the cursor is still on the lamp.
    let hint = telegraph_core::waybar::load_layout()
        .unwrap_or_default()
        .hint();
    let anchor = bar_anchor::anchor(&cfg.bar.namespace, hint, flag(args, "--center"));
    let session = Session::current();
    ensure_daemon()?;
    send(&if toggle {
        Request::Toggle { anchor, session }
    } else {
        Request::Show { anchor, session }
    })?;
    Ok(0)
}

/// Runs the new `telegraph bar` in this process after an upgrade replaced
/// the binary.
fn reexec_bar() {
    use std::os::unix::process::CommandExt;
    if let Some(exe) = paths::exe() {
        let err = std::process::Command::new(exe).arg("bar").exec();
        eprintln!("telegraph: cannot restart the bar module: {err}");
    }
}

/// The waybar module: a JSON line per change, straight from the daemon.
fn bar() -> Result<i32> {
    let offline = serde_json::to_string(&telegraph_core::bar::offline())?;
    let mut out = std::io::stdout().lock();
    let mut last = String::new();
    let mut started: Option<std::time::Instant> = None;
    loop {
        if paths::exe_replaced() {
            reexec_bar();
        }
        match telegraph_core::protocol::subscribe_raw(SubKind::Bar) {
            Ok(lines) => {
                for line in lines {
                    let Ok(line) = line else { break };
                    if line != last {
                        writeln!(out, "{line}")?;
                        out.flush()?;
                        last = line;
                    }
                }
            }
            Err(_) if started.is_none_or(|t| t.elapsed() > Duration::from_secs(10)) => {
                started = Some(std::time::Instant::now());
                let _ = ensure_daemon();
                continue;
            }
            Err(_) => {}
        }
        if last != offline {
            writeln!(out, "{offline}")?;
            out.flush()?;
            last = offline.clone();
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options() {
        let a: Vec<String> = ["--app", "Slack", "--since=2h", "--json"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(option(&a, "--app").unwrap(), Some("Slack"));
        assert_eq!(option(&a, "--since").unwrap(), Some("2h"));
        assert_eq!(option(&a, "--limit").unwrap(), None);
        assert!(flag(&a, "--json"));
        let bad: Vec<String> = vec!["--app".into()];
        assert!(option(&bad, "--app").is_err());
    }

    /// Every command and flag is in the man page and the completions.
    #[test]
    fn documented() {
        let man = include_str!("../../../packaging/man/telegraph.1");
        let bash = include_str!("../../../packaging/completions/telegraph.bash");
        let zsh = include_str!("../../../packaging/completions/_telegraph");
        let fish = include_str!("../../../packaging/completions/telegraph.fish");
        for word in [
            "toggle",
            "show",
            "hide",
            "dnd",
            "ls",
            "clear",
            "--all",
            "status",
            "doctor",
            "bar",
            "daemon",
            "restart",
            "--app",
            "--since",
            "--unread",
            "--limit",
            "--json",
            "--center",
            "--replace",
        ] {
            assert!(HELP.contains(word), "help lacks {word}");
            for (name, text) in [("man", man), ("bash", bash), ("zsh", zsh), ("fish", fish)] {
                let w = word.trim_start_matches('-');
                assert!(text.contains(w), "{name} lacks {word}");
            }
        }
    }
}

//! Startup: the application, the daemon subscription, and a watch that
//! rereads Telegraph's config when it changes. bar-anchor's `boot` and
//! `link` do the parts every drawer shares.

use crate::drawer::{Board, Msg, View};
use bar_anchor::{boot, link};
use gtk::glib;
use gtk::prelude::*;
use telegraph_core::model::Snapshot;
use telegraph_core::protocol::{Event, SubKind};

pub fn main() -> glib::ExitCode {
    if boot::version_flag("telegraph-board", &telegraph_core::version()) {
        return glib::ExitCode::SUCCESS;
    }
    let app = boot::application("io.github.nathanielinman.Telegraph");
    // `--shot <png> <snapshot.json> [unread|waiting|history|popups]`: draws
    // the drawer (or the popups) for a saved snapshot into a PNG and exits,
    // in plain windows, without the daemon.
    let args: Vec<String> = std::env::args().collect();
    let shot = args
        .iter()
        .position(|a| a == "--shot")
        .map(|i| args[i + 1..].to_vec());
    boot::on_activate_once(&app, move |app| {
        if shot.is_none() && !bar_anchor::drawer::layer_shell_available() {
            eprintln!("telegraph-board: this compositor does not support wlr-layer-shell");
        }
        let (tx, rx) = async_channel::unbounded::<Msg>();
        let board = Board::new(app, tx.clone(), shot.is_none());
        if let Some(a) = &shot {
            let out = a
                .first()
                .cloned()
                .unwrap_or_else(|| "telegraph-board.png".into());
            let snap: Option<Snapshot> = a
                .get(1)
                .and_then(|f| std::fs::read_to_string(f).ok())
                .and_then(|t| serde_json::from_str(&t).ok());
            let Some(snap) = snap else {
                eprintln!("telegraph-board: --shot <png> <snapshot.json> [view]");
                app.quit();
                return;
            };
            let what = a.get(2).map(String::as_str).unwrap_or("unread");
            board.load(snap);
            if what == "popups" {
                board.popups.window().present();
                board.popups.shoot(out.into(), app.clone());
            } else {
                board.popups.clear();
                board.set_view(View::parse(what).unwrap_or(View::Unread));
                board.show(None);
                board.shoot(out.into(), app.clone());
            }
            // Keep the board alive until the shot is taken.
            let keep = board.clone();
            boot::run_loop(rx, (), move |msg| keep.handle(msg));
            return;
        }
        // One drawer open at a time across the apps: another app's drawer
        // opening closes this one. Skip waking the main loop while hidden.
        let drawers = boot::join_drawers_when("telegraph", board.drawer.open_flag(), &tx, || {
            Msg::OtherDrawerOpened
        });
        {
            let popups = std::rc::Rc::downgrade(&board.popups);
            board
                .drawer
                .enable_idle_exit(app, std::time::Duration::from_secs(600), move || {
                    popups.upgrade().is_none_or(|p| !p.has_popups())
                });
        }
        boot::on_terminate({
            let (drawer, popups, app) = (board.drawer.clone(), board.popups.clone(), app.clone());
            move || {
                popups.clear();
                drawer.quit(&app)
            }
        });
        let watches = {
            let tx = tx.clone();
            // The suite's own config too, for the popups' scale.
            let suite = bar_anchor::config::config_path();
            let files = std::iter::once(telegraph_core::paths::config_file()).chain(suite);
            boot::watch_files(files, move || {
                let _ = tx.send_blocking(Msg::ConfigChanged);
            })
        };
        let sock = telegraph_core::paths::socket_path();
        let hello = telegraph_core::protocol::subscribe_line(SubKind::Board);
        link::follow(
            "telegraph-board",
            move || link::connect_unix(&sock, &hello),
            |line| serde_json::from_str::<Event>(line).ok(),
            move |l| tx.send_blocking(Msg::Link(l)).is_ok(),
        );
        boot::run_loop(rx, (drawers, watches), move |msg| board.handle(msg));
    });
    app.run_with_args::<&str>(&[])
}

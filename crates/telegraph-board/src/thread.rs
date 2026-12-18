//! Opening a notification as a T3 Code draft.

use crate::card::Errors;
use gtk::gio;
use gtk::prelude::*;
use std::process::{Command, Stdio};
use telegraph_core::model::Note;
use telegraph_core::thread::{SCHEME, link};

/// Whether an installed app takes T3 Code's links.
pub fn available() -> bool {
    gio::AppInfo::default_for_uri_scheme(SCHEME).is_some()
}

/// Drafts a thread about `n`. `from` is the window you pressed Enter in:
/// the compositor lets T3 Code take the focus on its behalf.
pub fn start(n: &Note, from: &impl IsA<gtk::Widget>, errors: &Errors) {
    let url = link(n);
    let token = from
        .display()
        .app_launch_context()
        .startup_notify_id(gio::AppInfo::default_for_uri_scheme(SCHEME).as_ref(), &[]);
    let errors = errors.clone();
    std::thread::spawn(move || {
        // In a scope of its own: a T3 Code that this starts must not stop
        // with telegraph.service. The description would otherwise be the
        // command line, and the journal keeps it.
        let mut scoped = Command::new("systemd-run");
        scoped.args([
            "--user",
            "--scope",
            "--collect",
            "--quiet",
            "--description=T3 Code, opened from Telegraph",
            "gio",
        ]);
        // Without systemd, as a plain child.
        if !open(scoped, &url, token.as_deref())
            && !open(Command::new("gio"), &url, token.as_deref())
        {
            let _ = errors.send_blocking("Could not open T3 Code".into());
        }
    });
}

/// Runs `gio open` on `url`. No pipes: the app it starts would hold them.
fn open(mut gio: Command, url: &str, token: Option<&str>) -> bool {
    gio.args(["open", url])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(t) = token {
        gio.env("XDG_ACTIVATION_TOKEN", t);
    }
    gio.status().is_ok_and(|s| s.success())
}

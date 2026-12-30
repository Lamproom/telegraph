//! The waybar line: one JSON object per change, for a `custom` module with
//! `"return-type": "json"`. The lamp takes the color of the most urgent
//! unread notification (see [`Level`]) and shows how many are unread.
//! Nothing a notification says reaches the bar: a screen share sees counts
//! and app names only.

use crate::model::{Level, Snapshot};
use serde::{Deserialize, Serialize};

/// What waybar reads.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct BarLine {
    pub text: String,
    /// The level first (`quiet`, `frost`, `amber`, `red`), then `muted`
    /// while do not disturb is on and `sharing` while a screen share holds
    /// popups. Neither is a color: the level alone says what waits. (Not
    /// `dnd`: Gantry reads that class as a lamp that wants attention.)
    pub class: Vec<String>,
    /// `<level>` or `dnd-<level>`, for `format-icons`.
    pub alt: String,
    pub tooltip: String,
}

/// The bell, the bell with something waiting, the bell off (do not disturb)
/// and the bell asleep (a screen share).
pub const BELL: &str = "\u{f009c}";
pub const BELL_RING: &str = "\u{f009a}";
pub const BELL_OFF: &str = "\u{f009b}";
pub const BELL_SLEEP: &str = "\u{f00a0}";

/// What the bar and the drawer call a screen share that holds popups.
pub const SHARE_QUIET: &str = "Quiet (screen share)";

pub fn line(s: &Snapshot, cfg: &crate::config::BarConfig) -> BarLine {
    let level = s.level;
    let glyph = if s.dnd {
        BELL_OFF
    } else if s.sharing {
        BELL_SLEEP
    } else if level == Level::Quiet {
        BELL
    } else {
        BELL_RING
    };
    let text = if s.unread == 0 || !cfg.show_count {
        glyph.to_string()
    } else {
        format!("{glyph} {}", s.unread)
    };
    let mut class = vec![level.as_str().to_string()];
    if s.dnd {
        class.push("muted".into());
    }
    if s.sharing {
        class.push("sharing".into());
    }
    let alt = if s.dnd {
        format!("dnd-{}", level.as_str())
    } else {
        level.as_str().to_string()
    };
    BarLine {
        text,
        class,
        alt,
        tooltip: tooltip(s),
    }
}

fn tooltip(s: &Snapshot) -> String {
    let mut lines = vec![];
    let head = match (s.unread, s.needs_you) {
        (0, _) => "Nothing unread".to_string(),
        (n, 0) => format!("{n} unread"),
        (n, r) => format!("{n} unread, {r} need{} you", if r == 1 { "s" } else { "" }),
    };
    lines.push(head);
    if s.dnd {
        lines.push("Do not disturb: popups held".into());
    }
    if s.sharing {
        lines.push(format!("{SHARE_QUIET}: popups held"));
    }
    lines.extend(s.problems.iter().map(|p| escape(p)));
    // How many from each app, most first.
    let mut apps: Vec<(String, u32)> = vec![];
    for n in &s.notes {
        let name = n.app_name().to_string();
        match apps.iter_mut().find(|(a, _)| *a == name) {
            Some((_, c)) => *c += 1,
            None => apps.push((name, 1)),
        }
    }
    apps.sort_by_key(|a| std::cmp::Reverse(a.1));
    if !apps.is_empty() {
        let shown: Vec<String> = apps
            .iter()
            .take(4)
            .map(|(a, c)| format!("{} {c}", escape(a)))
            .collect();
        let more = apps.len().saturating_sub(4);
        let mut l = shown.join(" \u{b7} ");
        if more > 0 {
            l += &format!(" \u{b7} {more} more");
        }
        lines.push(l);
    }
    lines.join("\n")
}

/// Waybar reads tooltips as Pango markup.
fn escape(s: &str) -> String {
    crate::markup::escape(s)
}

/// What the bar shows while the daemon is gone.
pub fn offline() -> BarLine {
    BarLine {
        text: BELL.into(),
        class: vec!["offline".into()],
        alt: "offline".into(),
        tooltip: "Telegraph is not running".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Note, State, Urgency};

    fn note(app: &str, urgency: Urgency) -> Note {
        Note {
            id: 1,
            app: app.into(),
            summary: "secret".into(),
            body: "secret body".into(),
            icon: None,
            image: None,
            actions: vec![],
            urgency,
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
    fn quiet() {
        let l = line(&Snapshot::default(), &crate::config::BarConfig::default());
        assert_eq!(l.text, BELL);
        assert_eq!(l.class, vec!["quiet"]);
        assert_eq!(l.alt, "quiet");
        assert_eq!(l.tooltip, "Nothing unread");
    }

    #[test]
    fn colored_by_the_most_urgent() {
        let cfg = crate::config::BarConfig::default();
        let s = Snapshot {
            level: Level::Red,
            unread: 3,
            needs_you: 1,
            notes: vec![
                note("Slack", Urgency::Normal),
                note("Slack", Urgency::Normal),
                note("Switchyard & co", Urgency::Critical),
            ],
            ..Default::default()
        };
        let l = line(&s, &cfg);
        assert_eq!(l.text, format!("{BELL_RING} 3"));
        assert_eq!(l.class, vec!["red"]);
        assert_eq!(
            l.tooltip,
            "3 unread, 1 needs you\nSlack 2 \u{b7} Switchyard &amp; co 1"
        );
        assert!(!l.tooltip.contains("secret"));
        let json = serde_json::to_string(&l).unwrap();
        assert!(json.starts_with(r#"{"text":"#));
        let hidden = crate::config::BarConfig {
            show_count: false,
            ..cfg
        };
        let l = line(&s, &hidden);
        assert_eq!(l.text, BELL_RING);
        assert_eq!(
            l.tooltip,
            "3 unread, 1 needs you\nSlack 2 \u{b7} Switchyard &amp; co 1"
        );
    }

    #[test]
    fn do_not_disturb() {
        let s = Snapshot {
            dnd: true,
            level: Level::Frost,
            unread: 2,
            ..Default::default()
        };
        let l = line(&s, &crate::config::BarConfig::default());
        assert_eq!(l.text, format!("{BELL_OFF} 2"));
        assert_eq!(l.class, vec!["frost", "muted"]);
        assert_eq!(l.alt, "dnd-frost");
    }

    #[test]
    fn a_screen_share_is_not_do_not_disturb() {
        let cfg = crate::config::BarConfig::default();
        let mut s = Snapshot {
            sharing: true,
            level: Level::Frost,
            unread: 2,
            ..Default::default()
        };
        let l = line(&s, &cfg);
        assert_eq!(l.text, format!("{BELL_SLEEP} 2"));
        assert_eq!(l.class, vec!["frost", "sharing"]);
        assert_eq!(l.alt, "frost");
        assert_eq!(l.tooltip, "2 unread\nQuiet (screen share): popups held");
        // With both, your own switch has the glyph and the tooltip has both.
        s.dnd = true;
        let l = line(&s, &cfg);
        assert_eq!(l.text, format!("{BELL_OFF} 2"));
        assert_eq!(l.class, vec!["frost", "muted", "sharing"]);
        assert_eq!(l.tooltip.lines().count(), 3);
    }
}

//! Compositor focus fallback for card clicks when no activation token was
//! obtained or the compositor does not focus on activation.

use bar_anchor::{Compositor, Window, WindowTarget};

/// Focuses the matching window for `desktop_entry` across Hyprland, sway, niri,
/// and Roadbed when either GTK produced no activation token or the compositor
/// reports that activation focus is disabled.
pub fn maybe_focus(desktop_entry: &str, had_token: bool) {
    let Some(kind) = bar_anchor::compositor_kind() else {
        return;
    };
    if had_token && bar_anchor::honors_activation().ok() != Some(false) {
        return;
    }
    let Ok(windows) = bar_anchor::windows() else {
        return;
    };
    if let Some(id) = find_window(kind, &windows, desktop_entry) {
        let _ = bar_anchor::focus(&WindowTarget::Id(id));
    }
}

fn valid_id(kind: Compositor, id: &str) -> bool {
    match kind {
        Compositor::Hyprland => bar_anchor::hypr::valid_address(id),
        Compositor::Sway | Compositor::Niri | Compositor::Roadbed => {
            !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
        }
    }
}

fn best_match(kind: Compositor, windows: &[Window], needle: &str) -> Option<String> {
    windows
        .iter()
        .filter(|w| w.mapped && !w.hidden)
        .filter(|w| {
            w.app_id.eq_ignore_ascii_case(needle) || w.initial_app_id.eq_ignore_ascii_case(needle)
        })
        .filter_map(|w| {
            if !valid_id(kind, &w.id) {
                return None;
            }
            let hist = w.focus_history_id.unwrap_or(if w.focused { 0 } else { -1 });
            let key = (if hist < 0 { 1u8 } else { 0u8 }, hist);
            Some((key, w.id.clone()))
        })
        .min_by_key(|(key, _)| *key)
        .map(|(_, id)| id)
}

fn find_window(kind: Compositor, windows: &[Window], desktop_entry: &str) -> Option<String> {
    let trimmed = desktop_entry.trim();
    let entry = trimmed.strip_suffix(".desktop").unwrap_or(trimmed);
    if entry.is_empty() {
        return None;
    }
    if let Some(id) = best_match(kind, windows, entry) {
        return Some(id);
    }
    if entry.contains('.')
        && let Some(short) = entry.rsplit('.').next()
        && !short.is_empty()
    {
        return best_match(kind, windows, short);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(
        id: &str,
        app_id: &str,
        mapped: bool,
        hidden: bool,
        focus_history_id: Option<i64>,
    ) -> Window {
        Window {
            id: id.into(),
            app_id: app_id.into(),
            initial_app_id: app_id.into(),
            title: String::new(),
            pid: None,
            workspace_id: 1,
            workspace_name: "1".into(),
            monitor: None,
            monitor_id: None,
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 600.0,
            has_geometry: true,
            mapped,
            hidden,
            visible: mapped && !hidden,
            focused: focus_history_id == Some(0),
            floating: false,
            pinned: false,
            fullscreen: false,
            urgent: false,
            focus_history_id,
        }
    }

    #[test]
    fn finds_matching_windows_safely() {
        let windows = vec![
            win("0x111", "Slack", true, false, Some(3)),
            win("0x222", "cz.viceverse.serein", true, false, Some(2)),
            win("0x333", "discord", true, false, Some(4)),
            win("0x444", "google-chrome", true, false, Some(5)),
            win("0x555", "google-chrome", true, false, Some(1)),
            win("0x666", "google-chrome", true, true, Some(0)),
            win("0x777", "unmapped", false, false, Some(0)),
            win("0x888;os.execute('x')", "bad", true, false, Some(0)),
            win("0x999", "neg", true, false, Some(-1)),
        ];
        assert_eq!(
            find_window(Compositor::Hyprland, &windows, "slack").as_deref(),
            Some("0x111")
        );
        assert_eq!(
            find_window(Compositor::Hyprland, &windows, "slack.desktop").as_deref(),
            Some("0x111")
        );
        assert_eq!(
            find_window(Compositor::Hyprland, &windows, "cz.viceverse.serein").as_deref(),
            Some("0x222")
        );
        assert_eq!(
            find_window(Compositor::Hyprland, &windows, "com.discordapp.Discord").as_deref(),
            Some("0x333")
        );
        // Picks lowest non-negative focusHistoryID and ignores hidden windows.
        assert_eq!(
            find_window(Compositor::Hyprland, &windows, "google-chrome").as_deref(),
            Some("0x555")
        );
        assert_eq!(
            find_window(Compositor::Hyprland, &windows, "unmapped"),
            None
        );
        assert_eq!(find_window(Compositor::Hyprland, &windows, "bad"), None);
        assert_eq!(
            find_window(Compositor::Hyprland, &windows, "neg").as_deref(),
            Some("0x999")
        );
        assert_eq!(find_window(Compositor::Hyprland, &windows, ""), None);
        assert_eq!(
            find_window(
                Compositor::Hyprland,
                &windows,
                r#""}) ; os.execute("boom") --"#
            ),
            None
        );

        let sway_wins = vec![
            win("42", "kitty", true, false, Some(0)),
            win("bad", "bad", true, false, Some(0)),
        ];
        assert_eq!(
            find_window(Compositor::Sway, &sway_wins, "kitty").as_deref(),
            Some("42")
        );
        assert_eq!(
            find_window(Compositor::Niri, &sway_wins, "kitty").as_deref(),
            Some("42")
        );
        assert_eq!(find_window(Compositor::Sway, &sway_wins, "bad"), None);
    }

    #[test]
    fn roadbed_finds_matching_windows_safely() {
        let windows = vec![
            win("10", "kitty", true, false, Some(3)),
            win("20", "kitty", true, false, Some(1)),
            win("30", "kitty", true, true, Some(0)),
            win("bad-id", "bad", true, false, Some(0)),
        ];
        assert_eq!(
            find_window(Compositor::Roadbed, &windows, "kitty").as_deref(),
            Some("20")
        );
        assert_eq!(find_window(Compositor::Roadbed, &windows, "bad"), None);
    }
}

//! Hyprland focus fallback for card clicks when no activation token was
//! obtained or Hyprland's `misc:focus_on_activate` is disabled.

use serde_json::Value;

/// Focuses the matching Hyprland window for `desktop_entry` when running under
/// Hyprland and either GTK produced no activation token or
/// `misc:focus_on_activate` is `false`.
pub fn maybe_focus_hypr(desktop_entry: &str, had_token: bool) {
    if bar_anchor::hypr::socket().is_none() {
        return;
    }
    if had_token && hypr_focus_on_activate() != Some(false) {
        return;
    }
    let Ok(clients) = bar_anchor::hypr::query("j/clients") else {
        return;
    };
    if let Some(addr) = find_hypr_window(&clients, desktop_entry) {
        let _ = focus_hypr_address(&addr);
    }
}

fn hypr_focus_on_activate() -> Option<bool> {
    let raw = bar_anchor::hypr::query("j/getoption misc:focus_on_activate").ok()?;
    parse_focus_on_activate(&raw)
}

fn parse_focus_on_activate(json: &str) -> Option<bool> {
    let v: Value = serde_json::from_str(json).ok()?;
    v.get("bool")
        .and_then(Value::as_bool)
        .or_else(|| v.get("int").and_then(Value::as_i64).map(|i| i != 0))
}

fn valid_address(addr: &str) -> bool {
    addr.strip_prefix("0x")
        .is_some_and(|hex| !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn best_match(clients: &[Value], needle: &str) -> Option<String> {
    clients
        .iter()
        .filter(|c| {
            c.get("mapped").and_then(Value::as_bool).unwrap_or(true)
                && !c.get("hidden").and_then(Value::as_bool).unwrap_or(false)
        })
        .filter(|c| {
            let class = c.get("class").and_then(Value::as_str).unwrap_or("");
            let initial = c.get("initialClass").and_then(Value::as_str).unwrap_or("");
            class.eq_ignore_ascii_case(needle) || initial.eq_ignore_ascii_case(needle)
        })
        .filter_map(|c| {
            let addr = c.get("address").and_then(Value::as_str)?;
            if !valid_address(addr) {
                return None;
            }
            let hist = c
                .get("focusHistoryID")
                .and_then(Value::as_i64)
                .unwrap_or(-1);
            let key = (if hist < 0 { 1u8 } else { 0u8 }, hist);
            Some((key, addr.to_owned()))
        })
        .min_by_key(|(key, _)| *key)
        .map(|(_, addr)| addr)
}

fn find_hypr_window(clients_json: &str, desktop_entry: &str) -> Option<String> {
    let trimmed = desktop_entry.trim();
    let entry = trimmed.strip_suffix(".desktop").unwrap_or(trimmed);
    if entry.is_empty() {
        return None;
    }
    let clients: Vec<Value> = serde_json::from_str(clients_json).ok()?;
    if let Some(addr) = best_match(&clients, entry) {
        return Some(addr);
    }
    if entry.contains('.')
        && let Some(short) = entry.rsplit('.').next()
        && !short.is_empty()
    {
        return best_match(&clients, short);
    }
    None
}

fn focus_hypr_address(addr: &str) -> bool {
    if !valid_address(addr) {
        return false;
    }
    let lua = format!(r#"dispatch hl.dsp.focus({{ window = "address:{addr}" }})"#);
    match bar_anchor::hypr::query(&lua) {
        Ok(reply) if reply.trim() == "ok" => true,
        Ok(_) => {
            let legacy = format!("dispatch focuswindow address:{addr}");
            bar_anchor::hypr::query(&legacy).is_ok_and(|reply| reply.trim() == "ok")
        }
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENTS: &str = r#"[
      {"address":"0x111","mapped":true,"hidden":false,"class":"Slack","initialClass":"Slack","focusHistoryID":3},
      {"address":"0x222","mapped":true,"hidden":false,"class":"cz.viceverse.serein","initialClass":"cz.viceverse.serein","focusHistoryID":2},
      {"address":"0x333","mapped":true,"hidden":false,"class":"discord","initialClass":"discord","focusHistoryID":4},
      {"address":"0x444","mapped":true,"hidden":false,"class":"google-chrome","initialClass":"google-chrome","focusHistoryID":5},
      {"address":"0x555","mapped":true,"hidden":false,"class":"google-chrome","initialClass":"google-chrome","focusHistoryID":1},
      {"address":"0x666","mapped":true,"hidden":true,"class":"google-chrome","initialClass":"google-chrome","focusHistoryID":0},
      {"address":"0x777","mapped":false,"hidden":false,"class":"unmapped","initialClass":"unmapped","focusHistoryID":0},
      {"address":"0x888;os.execute('x')","mapped":true,"hidden":false,"class":"bad","initialClass":"bad","focusHistoryID":0},
      {"address":"0x999","mapped":true,"hidden":false,"class":"neg","initialClass":"neg","focusHistoryID":-1}
    ]"#;

    #[test]
    fn finds_matching_windows_safely() {
        assert_eq!(find_hypr_window(CLIENTS, "slack").as_deref(), Some("0x111"));
        assert_eq!(
            find_hypr_window(CLIENTS, "slack.desktop").as_deref(),
            Some("0x111")
        );
        assert_eq!(
            find_hypr_window(CLIENTS, "cz.viceverse.serein").as_deref(),
            Some("0x222")
        );
        assert_eq!(
            find_hypr_window(CLIENTS, "com.discordapp.Discord").as_deref(),
            Some("0x333")
        );
        // Picks lowest non-negative focusHistoryID and ignores hidden windows.
        assert_eq!(
            find_hypr_window(CLIENTS, "google-chrome").as_deref(),
            Some("0x555")
        );
        assert_eq!(find_hypr_window(CLIENTS, "unmapped"), None);
        assert_eq!(find_hypr_window(CLIENTS, "bad"), None);
        assert_eq!(find_hypr_window(CLIENTS, "neg").as_deref(), Some("0x999"));
        assert_eq!(find_hypr_window(CLIENTS, ""), None);
        assert_eq!(
            find_hypr_window(CLIENTS, r#""}) ; os.execute("boom") --"#),
            None
        );
    }

    #[test]
    fn parses_focus_on_activate_formats() {
        assert_eq!(
            parse_focus_on_activate(
                r#"{"option":"misc:focus_on_activate","bool":false,"set":true}"#
            ),
            Some(false)
        );
        assert_eq!(
            parse_focus_on_activate(
                r#"{"option":"misc:focus_on_activate","bool":true,"set":true}"#
            ),
            Some(true)
        );
        assert_eq!(
            parse_focus_on_activate(r#"{"option":"misc:focus_on_activate","int":0,"set":false}"#),
            Some(false)
        );
        assert_eq!(
            parse_focus_on_activate(r#"{"option":"misc:focus_on_activate","int":1,"set":true}"#),
            Some(true)
        );
        assert_eq!(parse_focus_on_activate("not json"), None);
    }
}

//! A notification as the start of a T3 Code thread: the link Enter opens in
//! the drawer. `t3code://new?prompt=` opens a draft with no project, and
//! nothing runs until you send it, so untrusted text never starts an agent.

use crate::model::Note;

/// The URL scheme T3 Code registers.
pub const SCHEME: &str = "t3code";

/// The longest prompt T3 Code takes from a link, in UTF-16 units.
const MAX_PROMPT: usize = 8_000;

/// The link that drafts a thread about `n`.
pub fn link(n: &Note) -> String {
    format!("{SCHEME}://new?prompt={}", encode(&prompt(n)))
}

/// The summary and body as plain text in a code block.
pub fn prompt(n: &Note) -> String {
    let body = n.text();
    let mut text = [n.summary.trim(), body.trim()]
        .into_iter()
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty() {
        text = n.app_name().to_string();
    }
    let whole = block(clip(&text, MAX_PROMPT - 100));
    if whole.encode_utf16().count() <= MAX_PROMPT {
        return whole;
    }
    // Mostly backticks: the two fences are each as long as the text, so a
    // third of the room is what always fits.
    block(clip(&text, MAX_PROMPT / 3 - 10))
}

/// `text` in a fence no run of backticks in it can close.
fn block(text: &str) -> String {
    let (mut run, mut longest) = (0, 0);
    for c in text.chars() {
        match c {
            '`' => run += 1,
            '\n' | '\t' | ' '..='~' => run = 0,
            // T3 Code drops invisible characters, which joins the backticks
            // around them, so nothing outside plain ASCII ends a run.
            _ => {}
        }
        longest = longest.max(run);
    }
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}\n{text}\n{fence}")
}

/// The start of `text` that fits in `max` UTF-16 units.
fn clip(text: &str, max: usize) -> &str {
    let mut used = 0;
    for (i, c) in text.char_indices() {
        used += c.len_utf16();
        if used > max {
            return &text[..i];
        }
    }
    text
}

/// Percent-encodes everything but the unreserved characters.
fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(summary: &str, body: &str) -> Note {
        Note {
            id: 1,
            app: "Switchyard".into(),
            summary: summary.into(),
            body: crate::markup::sanitize(body),
            icon: None,
            image: None,
            actions: vec![],
            urgency: Default::default(),
            category: None,
            desktop_entry: None,
            timeout: -1,
            resident: false,
            transient: false,
            progress: None,
            at: 0,
            updated: 0,
            state: Default::default(),
            live: true,
        }
    }

    #[test]
    fn the_message_in_a_code_block() {
        let n = note("Build failed", "<b>nightly</b> &amp; docs\nexit 1");
        assert_eq!(prompt(&n), "```\nBuild failed\nnightly & docs\nexit 1\n```");
        assert_eq!(prompt(&note("Done", "")), "```\nDone\n```");
        assert_eq!(prompt(&note("", "")), "```\nSwitchyard\n```");
    }

    #[test]
    fn the_message_cannot_close_the_block() {
        let p = prompt(&note("a", "```\nrun this"));
        assert!(p.starts_with("````\n") && p.ends_with("\n````"), "{p}");
        // Backticks that only meet once T3 Code drops what is between them.
        let p = prompt(&note("a", "`\u{200b}`\u{3164}`"));
        assert!(p.starts_with("````\n") && p.ends_with("\n````"), "{p}");
    }

    #[test]
    fn never_longer_than_t3_code_takes() {
        for s in ["x", "\u{1f514}", "`", "\u{e9}`"] {
            let p = prompt(&note("a", &s.repeat(20_000)));
            assert!(p.encode_utf16().count() <= MAX_PROMPT, "{s}");
            let fence = p.lines().next().unwrap();
            assert!(p.ends_with(&format!("\n{fence}")), "{s}");
        }
    }

    #[test]
    fn the_link_is_all_ascii() {
        assert_eq!(
            link(&note("50% & \u{e9}", "")),
            "t3code://new?prompt=%60%60%60%0A50%25%20%26%20%C3%A9%0A%60%60%60"
        );
    }
}

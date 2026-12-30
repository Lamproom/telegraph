//! Notification bodies. The spec allows `<b>`, `<i>`, `<u>`, `<a href>` and
//! `<img>`, and senders send more than that: stray `&` and `<`, `<br>`,
//! HTML entities, unclosed tags. [`sanitize`] turns any of it into Pango
//! markup that always parses (GTK shows nothing for markup that does not),
//! and [`plain`] gives the text alone for search and the CLI.

const KEEP: [&str; 3] = ["b", "i", "u"];

/// Longest tag read as one, in bytes; a `<` with no `>` this near is text.
/// The search stops here too, so a body of nothing but `<` costs no more
/// than its length.
const TAG_MAX: usize = 2048;

/// Tags open at once; one nested deeper is dropped and its text stays.
const DEPTH_MAX: usize = 32;

/// Pango markup that is safe to hand to a label: the allowed tags,
/// balanced, everything else as text or dropped.
pub fn sanitize(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    // Open tags, with what closes each in the output.
    let mut open: Vec<(String, &'static str)> = vec![];
    let mut i = 0;
    while i < input.len() {
        let rest = &input[i..];
        let c = rest.chars().next().unwrap_or('\0');
        match c {
            '<' => match tag(rest) {
                Some((t, len)) => {
                    apply(&t, &mut open, &mut out);
                    i += len;
                }
                None => {
                    out.push_str("&lt;");
                    i += 1;
                }
            },
            '&' => match entity(rest) {
                Some((text, len)) => {
                    out.push_str(&text);
                    i += len;
                }
                None => {
                    out.push_str("&amp;");
                    i += 1;
                }
            },
            '>' => {
                out.push_str("&gt;");
                i += 1;
            }
            c => {
                if !c.is_control() || c == '\n' || c == '\t' {
                    out.push(c);
                }
                i += c.len_utf8();
            }
        }
    }
    while let Some((_, close)) = open.pop() {
        out.push_str(close);
    }
    out
}

/// A tag as written.
#[derive(Debug, PartialEq)]
struct Tag {
    name: String,
    closing: bool,
    attrs: String,
}

/// A tag at the start of `s` and its length, or `None` when the `<` is
/// text ("a < b", "<3").
fn tag(s: &str) -> Option<(Tag, usize)> {
    let near = &s.as_bytes()[1..s.len().min(TAG_MAX + 2)];
    let end = 1 + near.iter().position(|b| matches!(b, b'<' | b'>'))?;
    if s.as_bytes()[end] == b'<' {
        return None;
    }
    let inner = &s[1..end];
    let (closing, body) = match inner.strip_prefix('/') {
        Some(b) => (true, b),
        None => (false, inner),
    };
    let body = body.trim_end_matches('/').trim_end();
    let name_len = body
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(body.len());
    let name = &body[..name_len];
    if name.is_empty() || !name.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    let attrs = &body[name_len..];
    if !attrs.is_empty() && !attrs.starts_with(char::is_whitespace) {
        return None;
    }
    Some((
        Tag {
            name: name.to_ascii_lowercase(),
            closing,
            attrs: attrs.trim().to_string(),
        },
        end + 1,
    ))
}

fn apply(t: &Tag, open: &mut Vec<(String, &'static str)>, out: &mut String) {
    let name = t.name.as_str();
    if t.closing {
        // Close what this closes, and whatever was left open inside it.
        if let Some(at) = open.iter().rposition(|(n, _)| n == name) {
            while open.len() > at {
                if let Some((_, close)) = open.pop() {
                    out.push_str(close);
                }
            }
        }
        if matches!(name, "p" | "div") {
            out.push('\n');
        }
        return;
    }
    if open.len() >= DEPTH_MAX && (name == "a" || KEEP.contains(&name)) {
        return;
    }
    match name {
        n if KEEP.contains(&n) => {
            let (o, c) = match n {
                "b" => ("<b>", "</b>"),
                "i" => ("<i>", "</i>"),
                _ => ("<u>", "</u>"),
            };
            out.push_str(o);
            open.push((n.to_string(), c));
        }
        "a" => {
            let inside = open.iter().any(|(n, c)| n == "a" && !c.is_empty());
            match attr(&t.attrs, "href").filter(|h| safe_link(h)) {
                Some(href) if !inside => {
                    out.push_str("<a href=\"");
                    out.push_str(&escape(&href));
                    out.push_str("\">");
                    open.push(("a".into(), "</a>"));
                }
                _ => open.push(("a".into(), "")),
            }
        }
        "br" => out.push('\n'),
        "img" => {
            if let Some(alt) = attr(&t.attrs, "alt") {
                out.push_str(&escape(&alt));
            }
        }
        _ => {}
    }
}

/// Links a click may open: the web and mail, never a command or a file.
fn safe_link(href: &str) -> bool {
    let h = href.trim().to_ascii_lowercase();
    ["http://", "https://", "mailto:"]
        .iter()
        .any(|p| h.starts_with(p))
}

/// An attribute's value, entities read.
fn attr(attrs: &str, want: &str) -> Option<String> {
    let mut rest = attrs;
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            return None;
        }
        let name_len = rest
            .find(|c: char| c == '=' || c.is_whitespace())
            .unwrap_or(rest.len());
        let name = rest[..name_len].to_ascii_lowercase();
        rest = rest[name_len..].trim_start();
        let value;
        if let Some(r) = rest.strip_prefix('=') {
            let r = r.trim_start();
            let (v, after) = match r.chars().next() {
                Some(q @ ('"' | '\'')) => {
                    let close = r[1..].find(q).map(|e| e + 1).unwrap_or(r.len());
                    (&r[1..close], r.get(close + 1..).unwrap_or(""))
                }
                _ => {
                    let e = r.find(char::is_whitespace).unwrap_or(r.len());
                    (&r[..e], &r[e..])
                }
            };
            value = v.to_string();
            rest = after;
        } else {
            value = String::new();
        }
        if name == want {
            return Some(plain(&value));
        }
    }
}

/// A character reference at the start of `s`, as markup Pango reads, and
/// its length; `None` when the `&` is text.
fn entity(s: &str) -> Option<(String, usize)> {
    let end = semicolon(s)?;
    let name = &s[1..end];
    let text = match name {
        "amp" | "lt" | "gt" | "quot" | "apos" => format!("&{name};"),
        "nbsp" => "\u{a0}".into(),
        _ => {
            let ch = name
                .strip_prefix("#x")
                .or_else(|| name.strip_prefix("#X"))
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| name.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32)
                .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')?;
            escape(&ch.to_string())
        }
    };
    Some((text, end + 1))
}

/// Where a character reference that starts `s` ends, if it is short
/// enough to be one.
fn semicolon(s: &str) -> Option<usize> {
    s.char_indices()
        .take(12)
        .find(|(_, c)| *c == ';')
        .map(|(i, _)| i)
}

/// Text as markup.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// Text cut to at most `max` bytes, at a character, with an ellipsis when
/// any of it went.
pub fn cut(s: &str, max: usize) -> std::borrow::Cow<'_, str> {
    if s.len() <= max {
        return s.into();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\u{2026}", s[..end].trim_end()).into()
}

/// The start of a sanitized body, for a label that shows a few lines of it:
/// Pango lays out everything it is given, and a pasted log would hold up
/// the window. The markup stays balanced.
pub fn clip(markup: &str, max: usize) -> std::borrow::Cow<'_, str> {
    if markup.len() <= max {
        return markup.into();
    }
    // Cutting can only break the tag or reference it lands in.
    let mut end = max;
    while !markup.is_char_boundary(end) {
        end -= 1;
    }
    let mut head = &markup[..end];
    for (start, stop) in [('<', '>'), ('&', ';')] {
        if let Some(at) = head.rfind(start)
            && !head[at..].contains(stop)
        {
            head = &head[..at];
        }
    }
    sanitize(&format!("{}\u{2026}", head.trim_end())).into()
}

/// The text of markup (or of a body as sent): tags dropped, entities read.
pub fn plain(markup: &str) -> String {
    let mut out = String::with_capacity(markup.len());
    let mut i = 0;
    while i < markup.len() {
        let rest = &markup[i..];
        let c = rest.chars().next().unwrap_or('\0');
        if c == '<'
            && let Some((t, len)) = tag(rest)
        {
            match t.name.as_str() {
                "br" => out.push('\n'),
                "img" if !t.closing => {
                    if let Some(alt) = attr(&t.attrs, "alt") {
                        out.push_str(&alt);
                    }
                }
                "p" | "div" if t.closing => out.push('\n'),
                _ => {}
            }
            i += len;
            continue;
        }
        if c == '&'
            && let Some(end) = semicolon(rest)
        {
            let name = &rest[1..end];
            let ch = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some('\u{a0}'),
                _ => name
                    .strip_prefix("#x")
                    .or_else(|| name.strip_prefix("#X"))
                    .and_then(|h| u32::from_str_radix(h, 16).ok())
                    .or_else(|| name.strip_prefix('#').and_then(|d| d.parse().ok()))
                    .and_then(char::from_u32),
            };
            if let Some(ch) = ch {
                out.push(ch);
                i += end + 1;
                continue;
            }
        }
        out.push(c);
        i += c.len_utf8();
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_allowed_tags() {
        assert_eq!(
            sanitize("<b>bold</b> and <i>it</i>"),
            "<b>bold</b> and <i>it</i>"
        );
        assert_eq!(sanitize("<U>under</U>"), "<u>under</u>");
    }

    #[test]
    fn text_that_looks_like_markup_stays_text() {
        assert_eq!(sanitize("a < b && c > d"), "a &lt; b &amp;&amp; c &gt; d");
        assert_eq!(sanitize("<3 you"), "&lt;3 you");
        assert_eq!(sanitize("fish & chips"), "fish &amp; chips");
        assert_eq!(sanitize("AT&T;"), "AT&amp;T;");
    }

    #[test]
    fn entities_are_read_or_escaped() {
        assert_eq!(
            sanitize("&amp; &lt; &#38; &#x41; &nbsp;x"),
            "&amp; &lt; &amp; A \u{a0}x"
        );
        assert_eq!(sanitize("&bogus; &#1114112;"), "&amp;bogus; &amp;#1114112;");
    }

    #[test]
    fn unclosed_and_stray_tags_balance() {
        assert_eq!(sanitize("<b>never closed"), "<b>never closed</b>");
        assert_eq!(sanitize("stray</b> end"), "stray end");
        assert_eq!(sanitize("<b><i>x</b> y</i>"), "<b><i>x</i></b> y");
    }

    #[test]
    fn unknown_tags_go_and_their_text_stays() {
        assert_eq!(sanitize("<span color='red'>hi</span>"), "hi");
        assert_eq!(sanitize("line<br>two<br/>three"), "line\ntwo\nthree");
        assert_eq!(sanitize("<p>one</p><p>two</p>"), "one\ntwo\n");
        assert_eq!(sanitize(r#"<img src="x.png" alt="a cat"/>"#), "a cat");
        assert_eq!(sanitize(r#"<img src="x.png">"#), "");
    }

    #[test]
    fn links_are_web_or_mail_only() {
        assert_eq!(
            sanitize(r#"see <a href="https://x.io/?a=1&amp;b=2">here</a>"#),
            r#"see <a href="https://x.io/?a=1&amp;b=2">here</a>"#
        );
        assert_eq!(sanitize(r#"<a href="file:///etc/passwd">x</a>"#), "x");
        assert_eq!(sanitize("<a>bare</a>"), "bare");
        assert_eq!(
            sanitize(r#"<a href='https://a'>1<a href="https://b">2</a></a>"#),
            r#"<a href="https://a">12</a>"#
        );
    }

    #[test]
    fn multibyte_text_near_an_ampersand() {
        assert_eq!(sanitize("&é€ü"), "&amp;é€ü");
        assert_eq!(plain("&é€ü;"), "&é€ü;");
    }

    #[test]
    fn control_characters_go() {
        assert_eq!(sanitize("a\u{7}b\nc"), "ab\nc");
    }

    /// Bodies that took seconds each: every `<` looked through the rest.
    #[test]
    fn hostile_bodies_cost_their_length() {
        let start = std::time::Instant::now();
        assert_eq!(sanitize(&"<".repeat(1_000_000)).len(), 4_000_000);
        plain(&"<".repeat(1_000_000));
        let nested = "<b>".repeat(50_000) + &"<i>".repeat(50_000) + &"</i>".repeat(50_000);
        let out = sanitize(&nested);
        assert_eq!(out.matches("<b>").count(), out.matches("</b>").count());
        assert!(start.elapsed() < std::time::Duration::from_secs(3));
    }

    #[test]
    fn clipping_keeps_markup_whole() {
        assert_eq!(clip("<b>short</b>", 100), "<b>short</b>");
        assert_eq!(clip("<b>bold text</b>", 9), "<b>bold t\u{2026}</b>");
        // Never inside a tag or a reference.
        let long = r#"see <a href="https://x.io/?a=1&amp;b=2">here</a> &amp; <i>é</i>"#;
        for max in 0..long.len() {
            let c = clip(long, max);
            assert_eq!(sanitize(&c), c, "cut at {max}");
            assert!(!plain(&c).contains("href"), "cut at {max}: {c}");
        }
        assert_eq!(cut("é€ü", 4), "é\u{2026}");
    }

    #[test]
    fn plain_text() {
        assert_eq!(
            plain("<b>Build</b> &amp; deploy<br>done"),
            "Build & deploy\ndone"
        );
        assert_eq!(plain("  a &lt;3 b  "), "a <3 b");
        assert_eq!(plain("a < b"), "a < b");
    }
}

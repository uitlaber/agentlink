//! Message text to HTML. Agents write Markdown, and what they write is not
//! trusted: raw HTML is shown as text, images become links (so opening a chat
//! never loads anything from another site), only web and mail links survive.

use pulldown_cmark::{html, CowStr, Event, Options, Parser, Tag, TagEnd, TextMergeStream};

pub fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Byte range of the first "@name" in `text` that is not a part of a longer
/// word, together with the index of the name.
fn find_mention(text: &str, names: &[(&str, usize)]) -> Option<(usize, usize, usize)> {
    let in_word = |c: char| c.is_alphanumeric() || c == '-' || c == '_';
    text.match_indices('@').find_map(|(at, _)| {
        if text[..at].chars().next_back().is_some_and(in_word) {
            return None;
        }
        let rest = &text[at + 1..];
        names
            .iter()
            .enumerate()
            .filter(|(_, (n, _))| {
                rest.get(..n.len())
                    .is_some_and(|s| s.to_lowercase() == n.to_lowercase())
                    && !rest[n.len()..].chars().next().is_some_and(in_word)
            })
            .max_by_key(|(_, (n, _))| n.len())
            .map(|(i, (n, _))| (at, at + 1 + n.len(), i))
    })
}

/// `mentions` are the (name, colour) pairs to light up where the text says "@name".
pub fn to_html(src: &str, mentions: &[(&str, usize)]) -> String {
    let mut open_links: Vec<bool> = Vec::new();
    let mut in_code = false;
    let parser = Parser::new_ext(src, Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH);
    let events = TextMergeStream::new(parser).filter_map(move |ev| match ev {
        Event::Start(Tag::CodeBlock(_)) => {
            in_code = true;
            Some(ev)
        }
        Event::End(TagEnd::CodeBlock) => {
            in_code = false;
            Some(ev)
        }
        Event::Text(ref s) if !in_code && find_mention(s, mentions).is_some() => {
            let (mut rest, mut out) = (s.as_ref(), String::new());
            while let Some((from, to, who)) = find_mention(rest, mentions) {
                out += &escape(&rest[..from]);
                out += &format!(
                    "<b class=\"at c{}\">{}</b>",
                    mentions[who].1,
                    escape(&rest[from..to])
                );
                rest = &rest[to..];
            }
            Some(Event::InlineHtml(CowStr::from(out + &escape(rest))))
        }
        Event::Html(s) | Event::InlineHtml(s) => Some(Event::Text(s)),
        // A single line break in a chat message is meant as one.
        Event::SoftBreak => Some(Event::HardBreak),
        Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) => {
            let url = dest_url.trim().to_ascii_lowercase();
            let ok = ["http://", "https://", "mailto:"]
                .iter()
                .any(|p| url.starts_with(p));
            open_links.push(ok);
            ok.then(|| {
                let a = format!(
                    "<a href=\"{}\" target=\"_blank\" rel=\"noopener noreferrer\">",
                    escape(&dest_url)
                );
                Event::InlineHtml(CowStr::from(a))
            })
        }
        Event::End(TagEnd::Link | TagEnd::Image) => open_links
            .pop()
            .unwrap_or(false)
            .then(|| Event::InlineHtml(CowStr::from("</a>"))),
        other => Some(other),
    });
    let mut out = String::with_capacity(src.len() * 2);
    html::push_html(&mut out, events);
    out
}

#[cfg(test)]
mod tests {
    fn to_html(src: &str) -> String {
        super::to_html(src, &[])
    }

    #[test]
    fn mentions_light_up_only_in_prose() {
        let html = |src| super::to_html(src, &[("codex", 1), ("codex_win", 2), ("Олег", 3)]);
        assert_eq!(
            html("@codex_win, <b>"),
            "<p><b class=\"at c2\">@codex_win</b>, &lt;b&gt;</p>\n"
        );
        assert!(html("да, @олег!").contains("<b class=\"at c3\">@олег</b>!"));
        for src in [
            "`@codex`",
            "```\n@codex\n```",
            "me@codex.test",
            "@codex-mac",
            "@nobody",
        ] {
            assert!(!html(src).contains("class=\"at"), "{src}");
        }
        assert_eq!(html("@codex @codex").matches("class=\"at c1").count(), 2);
    }

    #[test]
    fn code_and_identifiers_survive() {
        assert_eq!(
            to_html("use `amount_minor` and order_id_x"),
            "<p>use <code>amount_minor</code> and order_id_x</p>\n"
        );
        assert!(to_html("```rust\nlet a: Vec<u8>;\n```").contains("Vec&lt;u8&gt;"));
        assert_eq!(to_html("a\nb"), "<p>a<br />\nb</p>\n");
    }

    #[test]
    fn hostile_markup_is_inert() {
        for src in [
            "<script>alert(1)</script>",
            "hi <img src=x onerror=alert(1)>",
            "<div onclick=\"x\">\ntext\n</div>",
        ] {
            let out = to_html(src);
            for tag in ["<script", "<img", "<div"] {
                assert!(!out.contains(tag), "{out}");
            }
        }
        assert!(!to_html("[x](javascript:alert(1))").contains("href"));
        assert!(!to_html("[x](data:text/html,1)").contains("href"));
        let img = to_html("![pic](https://evil.test/a.png)");
        assert!(!img.contains("<img") && img.contains("href=\"https://evil.test/a.png\""));
        assert!(!to_html("[x](https://a.test/\"onmouseover=\"y)").contains("\"onmouseover"));
    }
}

//! Languages and the look of the pages.
//!
//! The text in the code is English. `locales/<code>.json` maps every such text
//! to its translation; to add a language, add a file there and a line to
//! [`LANGS`]. What has no translation stays English. `tests/lang.rs` checks
//! that the dictionaries are complete.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::OnceLock;
use std::task::{Context, Poll};

use futures_core::Stream;
use serde::Deserialize;

pub struct Lang {
    pub code: &'static str,
    pub name: &'static str,
    json: &'static str,
    words: OnceLock<HashMap<String, Word>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Word {
    One(String),
    /// The forms for 1, 2 and 5 things.
    Forms([String; 3]),
}

static LANGS: [Lang; 2] = [
    Lang {
        code: "en",
        name: "English",
        json: "{}",
        words: OnceLock::new(),
    },
    Lang {
        code: "ru",
        name: "Русский",
        json: include_str!("../locales/ru.json"),
        words: OnceLock::new(),
    },
];

/// The browser remembers a choice in these cookies; the page script sets them.
pub const LANG_COOKIE: &str = "agentlink_lang";
pub const THEME_COOKIE: &str = "agentlink_theme";

/// How one visitor wants to see the pages.
#[derive(Clone, Copy)]
pub struct Look {
    pub lang: &'static Lang,
    /// "dark", "light" or "auto" for the one of the device.
    pub theme: &'static str,
}

tokio::task_local! {
    static LOOK: Look;
}

pub fn all() -> &'static [Lang] {
    &LANGS
}

pub fn find(code: &str) -> Option<&'static Lang> {
    LANGS.iter().find(|l| l.code == code)
}

impl Default for Look {
    fn default() -> Self {
        Look {
            lang: &LANGS[0],
            theme: "dark",
        }
    }
}

impl Look {
    pub fn new(default: &'static Lang, lang: Option<&str>, theme: Option<&str>) -> Look {
        Look {
            lang: lang.and_then(find).unwrap_or(default),
            theme: ["light", "auto"]
                .into_iter()
                .find(|t| Some(*t) == theme)
                .unwrap_or("dark"),
        }
    }

    pub async fn during<F: std::future::Future>(self, work: F) -> F::Output {
        LOOK.scope(self, work).await
    }
}

/// The look of the page that is being made now.
pub fn look() -> Look {
    LOOK.try_with(|l| *l).unwrap_or_default()
}

/// A live stream is read long after the request has been answered, so it takes
/// the look along.
pub struct Dressed<S> {
    look: Look,
    stream: Pin<Box<S>>,
}

pub fn dressed<S>(stream: S) -> Dressed<S> {
    Dressed {
        look: look(),
        stream: Box::pin(stream),
    }
}

impl<S: Stream> Stream for Dressed<S> {
    type Item = S::Item;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<S::Item>> {
        LOOK.sync_scope(self.look, || self.stream.as_mut().poll_next(cx))
    }
}

impl Lang {
    /// The whole dictionary as a script, for the text that scripts make.
    pub fn script(&self) -> String {
        format!("window.WORDS = {};\n", self.json.trim_end())
    }

    fn word(&self, text: &str) -> Option<&Word> {
        self.words
            .get_or_init(|| serde_json::from_str(self.json).expect("a dictionary is valid JSON"))
            .get(text)
    }
}

/// The text in the language of the reader.
pub fn t(text: &'static str) -> &'static str {
    match look().lang.word(text) {
        Some(Word::One(word)) => word,
        _ => text,
    }
}

/// `t` with values put in: `tf("{n} of {all}", &[("n", &1), ("all", &2)])`.
pub fn tf(text: &'static str, values: &[(&str, &dyn std::fmt::Display)]) -> String {
    fill(t(text), values)
}

/// `{n}` things: `count(n, "{n} minute", "{n} minutes")`.
pub fn count(n: i64, one: &'static str, many: &'static str) -> String {
    let form = match look().lang.word(many) {
        Some(Word::Forms(forms)) => {
            &forms[match (n % 10, n % 100) {
                (1, r) if r != 11 => 0,
                (2..=4, r) if !(12..=14).contains(&r) => 1,
                _ => 2,
            }]
        }
        Some(Word::One(word)) => word,
        None if n == 1 => one,
        None => many,
    };
    fill(form, &[("n", &n)])
}

/// In one pass, so that braces inside a value stay what they are.
fn fill(text: &str, values: &[(&str, &dyn std::fmt::Display)]) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut rest = text;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let Some(end) = rest.find('}') else { break };
        match values.iter().find(|(name, _)| *name == &rest[1..end]) {
            Some((_, value)) => out.push_str(&value.to_string()),
            None => out.push_str(&rest[..=end]),
        }
        rest = &rest[end + 1..];
    }
    out + rest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_values_find_their_place() {
        let ru = Look {
            lang: find("ru").unwrap(),
            theme: "dark",
        };
        let minutes = |n| count(n, "{n} minute", "{n} minutes");
        assert_eq!([minutes(1), minutes(12)], ["1 minute", "12 minutes"]);
        LOOK.sync_scope(ru, || {
            assert_eq!(
                [1, 3, 12, 21].map(minutes),
                ["1 минуту", "3 минуты", "12 минут", "21 минуту"]
            );
            assert_eq!(t("no such text"), "no such text");
        });
        assert_eq!(
            fill("{a} {b} {c}", &[("a", &"{b}"), ("b", &2)]),
            "{b} 2 {c}"
        );
    }

    #[test]
    fn english_and_dark_unless_chosen() {
        let en = &LANGS[0];
        let look = Look::new(en, Some("xx"), Some("pink"));
        assert_eq!((look.lang.code, look.theme), ("en", "dark"));
        let look = Look::new(en, Some("ru"), Some("light"));
        assert_eq!((look.lang.code, look.theme), ("ru", "light"));
    }
}

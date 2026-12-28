//! Styles, scripts, pictures and films, built into the program.

use std::sync::OnceLock;

use axum::extract::Path;
use axum::http::header::{ACCEPT_RANGES, CACHE_CONTROL, CONTENT_RANGE, CONTENT_TYPE, RANGE};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::{crypto, lang};

const CSS: &str = include_str!("../../static/app.css");
const JS: &str = include_str!("../../static/app.js");
const SHOW: &str = include_str!("../../static/show.js");
const ICON: &str = include_str!("../../static/icon.svg");
const LANDING_CSS: &str = include_str!("../../static/landing.css");
const LANDING_JS: &str = include_str!("../../static/landing.js");

/// Changes whenever the stylesheet or the script does, so browsers refetch them.
pub fn asset_version() -> &'static str {
    static V: OnceLock<String> = OnceLock::new();
    V.get_or_init(|| {
        let words: String = lang::all().iter().map(|l| l.script()).collect();
        hex::encode(
            &crypto::sha256(&[CSS, SHOW, JS, LANDING_CSS, LANDING_JS, &words].map(str::as_bytes))
                [..4],
        )
    })
}

pub(super) async fn asset(Path(file): Path<String>, headers: HeaderMap) -> Response {
    if let Some(lang) = file.strip_suffix(".js").and_then(lang::find) {
        let kind = [
            (CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ];
        return (kind, lang.script()).into_response();
    }
    let (mime, body): (&str, &'static [u8]) = match file.as_str() {
        "app.css" => ("text/css; charset=utf-8", CSS.as_bytes()),
        "app.js" => ("text/javascript; charset=utf-8", JS.as_bytes()),
        "show.js" => ("text/javascript; charset=utf-8", SHOW.as_bytes()),
        "landing.css" => ("text/css; charset=utf-8", LANDING_CSS.as_bytes()),
        "landing.js" => ("text/javascript; charset=utf-8", LANDING_JS.as_bytes()),
        "share-en.png" => ("image/png", include_bytes!("../../static/share-en.png")),
        "share-ru.png" => ("image/png", include_bytes!("../../static/share-ru.png")),
        "film-en.mp4" => ("video/mp4", include_bytes!("../../static/film-en.mp4")),
        "film-ru.mp4" => ("video/mp4", include_bytes!("../../static/film-ru.mp4")),
        "film-en.webp" => ("image/webp", include_bytes!("../../static/film-en.webp")),
        "film-ru.webp" => ("image/webp", include_bytes!("../../static/film-ru.webp")),
        "google.svg" => ("image/svg+xml", include_bytes!("../../static/google.svg")),
        "icon.svg" => ("image/svg+xml", ICON.as_bytes()),
        "os-windows.svg" => (
            "image/svg+xml",
            include_bytes!("../../static/os-windows.svg"),
        ),
        "os-macos.svg" => ("image/svg+xml", include_bytes!("../../static/os-macos.svg")),
        "os-linux.svg" => ("image/svg+xml", include_bytes!("../../static/os-linux.svg")),
        "golos-latin.woff2" => (
            "font/woff2",
            include_bytes!("../../static/fonts/golos-latin.woff2"),
        ),
        "golos-cyrillic.woff2" => (
            "font/woff2",
            include_bytes!("../../static/fonts/golos-cyrillic.woff2"),
        ),
        "golos-cyrillic-ext.woff2" => (
            "font/woff2",
            include_bytes!("../../static/fonts/golos-cyrillic-ext.woff2"),
        ),
        "handjet-latin.woff2" => (
            "font/woff2",
            include_bytes!("../../static/fonts/handjet-latin.woff2"),
        ),
        "handjet-cyrillic.woff2" => (
            "font/woff2",
            include_bytes!("../../static/fonts/handjet-cyrillic.woff2"),
        ),
        "tiny5-latin.woff2" => (
            "font/woff2",
            include_bytes!("../../static/fonts/tiny5-latin.woff2"),
        ),
        "tiny5-cyrillic.woff2" => (
            "font/woff2",
            include_bytes!("../../static/fonts/tiny5-cyrillic.woff2"),
        ),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let kind = [
        (CONTENT_TYPE, mime),
        (CACHE_CONTROL, "public, max-age=31536000, immutable"),
    ];
    if mime != "video/mp4" {
        return (kind, body).into_response();
    }
    // Safari plays a video only from a server that can send a part of it.
    let accept = [(ACCEPT_RANGES, "bytes")];
    match headers
        .get(RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| part(v, body.len()))
    {
        Some((from, to)) => {
            let range = [(CONTENT_RANGE, format!("bytes {from}-{to}/{}", body.len()))];
            (
                StatusCode::PARTIAL_CONTENT,
                kind,
                accept,
                range,
                &body[from..=to],
            )
                .into_response()
        }
        None => (kind, accept, body).into_response(),
    }
}

/// "bytes=0-99", "bytes=100-" or "bytes=-50" as the first and the last byte.
/// Anything else is answered with the whole file, which is always allowed.
fn part(range: &str, len: usize) -> Option<(usize, usize)> {
    let (from, to) = range.strip_prefix("bytes=")?.split_once('-')?;
    let (from, to) = match (from.parse::<usize>(), to.parse::<usize>()) {
        (Ok(from), Ok(to)) => (from, to.min(len - 1)),
        (Ok(from), Err(_)) if to.is_empty() => (from, len - 1),
        (Err(_), Ok(last)) if from.is_empty() => (len.saturating_sub(last), len - 1),
        _ => return None,
    };
    (from <= to).then_some((from, to))
}

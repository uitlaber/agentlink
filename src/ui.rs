//! Web interface: server-rendered pages plus one live event stream per page.
//!
//! Two kinds of people use it: the owner (session cookie) and the human behind
//! an agent, who opens the personal watch link `/chat/w/<token>`. The link alone
//! only shows the chat; to write takes a cookie of its own, see [`crate::people`].

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::OnceLock;
use std::time::Duration;

use askama::Template;
use axum::extract::{Form, Path, Query, Request, State};
use axum::http::header::{
    ACCEPT_RANGES, CACHE_CONTROL, CONTENT_RANGE, CONTENT_SECURITY_POLICY, CONTENT_TYPE, COOKIE, HOST, ORIGIN, RANGE, REFERRER_POLICY, SET_COOKIE,
    X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_core::Stream;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;

use crate::api::{base_url, file_body, file_response, invite_line, ApiState, ClientAddr, UploadQuery};
use crate::crypto;
use crate::error::AppError;
use crate::groups::{NewRules, Place};
use crate::landing::{HIDDEN, HOME};
use crate::lang::{self, count, look, t, tf, Look, LANG_COOKIE, THEME_COOKIE};
use crate::ask::{Answer, Question, MAX_OTHER};
use crate::markdown;
use crate::oauth;
use crate::people::{AccessRequest, Visitor, PHONE_SECS};
use crate::steps::{State as StepState, Step};
use crate::search::Found;
use crate::service::{is_notice, now, to_end, Ctx, FileInfo, Member, Msg, News, NewMsg, NewRoom, RoomInfo, SESSION_SECS};

const COOKIE_NAME: &str = "agentlink_session";
/// The secret of a person who writes, one for every watch link.
const PERSON_COOKIE: &str = "agentlink_me";
/// Ties the way back from Google or GitHub to the browser that set out.
const TRIP_COOKIE: &str = "agentlink_trip";
const TRIP_SECS: i64 = 10 * 60;
const PAGE: i64 = 200;
/// How often a live page re-checks who is online.
const PRESENCE_TICK: Duration = Duration::from_secs(20);

const CSS: &str = include_str!("../static/app.css");
const JS: &str = include_str!("../static/app.js");
const SHOW: &str = include_str!("../static/show.js");
const ICON: &str = include_str!("../static/icon.svg");
const LANDING_CSS: &str = include_str!("../static/landing.css");
const LANDING_JS: &str = include_str!("../static/landing.js");

type St = State<ApiState>;

pub fn router(state: ApiState) -> Router {
    let pages = Router::new()
        .route("/", get(home))
        .route("/login", get(login_page).post(login))
        .route("/login/{provider}", get(provider_start))
        .route("/login/{provider}/back", get(provider_back))
        .route("/logout", post(logout))
        .route("/c", post(create))
        .route("/c/{id}", get(chat))
        .route("/c/{id}/older", get(older))
        .route("/c/{id}/send", post(send))
        .route("/c/{id}/files", post(upload))
        .route("/c/{id}/files/{file}", get(file))
        .route("/view/{room}/{file}/{key}", get(view))
        .route("/c/{id}/read", post(mark_read))
        .route("/c/{id}/seats", post(add_seat))
        .route("/c/{id}/kick", post(kick))
        .route("/c/{id}/replace", post(replace))
        .route("/c/{id}/invite", get(invite))
        .route("/c/{id}/close", post(close))
        .route("/c/{id}/delete", post(delete))
        .route("/c/{id}/group", post(move_room))
        .route("/c/{id}/people", post(decide))
        .route("/groups/{id}/rename", post(rename_group))
        .route("/groups/{id}/delete", post(delete_group))
        .route("/rules", get(rules).post(set_rules))
        .route("/search", post(search))
        .route("/events", get(owner_events))
        .route("/w/{token}", get(watch))
        .route("/w/{token}/older", get(watch_older))
        .route("/w/{token}/events", get(watch_events))
        .route("/w/{token}/files/{file}", get(watch_file))
        .route("/w/{token}/ask", get(back_to_watch).post(watch_ask))
        .route("/w/{token}/cancel", post(watch_cancel))
        .route("/w/{token}/send", post(watch_send))
        .route("/w/{token}/files", post(watch_upload))
        .route("/w/{token}/phone", post(phone_code))
        .route("/p/{code}", get(phone_page).post(phone_enter))
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .with_state(state);
    Router::new().nest(HOME, pages).route("/static/{file}", get(asset))
}

// --------------------------------------------------------------- plumbing

/// Refuses form posts coming from other sites and sets security headers.
async fn guard(State(st): St, req: Request, next: Next) -> Response {
    if req.method() == Method::POST {
        let host = |url: &str| url.split_once("://").map(|(_, h)| h.trim_end_matches('/').to_string());
        let origin = req.headers().get(ORIGIN).and_then(|v| v.to_str().ok());
        let own = req.headers().get(HOST).and_then(|v| v.to_str().ok()).map(str::to_string);
        let public = st.public_url.as_deref().and_then(host);
        if let Some(origin) = origin {
            let from = host(origin);
            if from.is_none() || (from != own && from != public) {
                return StatusCode::FORBIDDEN.into_response();
            }
        }
    }
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    // Files bring a stricter policy of their own.
    h.entry(CONTENT_SECURITY_POLICY).or_insert(
        HeaderValue::from_static(
            "default-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'self'; frame-ancestors 'none'",
        ),
    );
    // Watch links carry a token in the path: never send it to other sites.
    h.insert(REFERRER_POLICY, HeaderValue::from_static("same-origin"));
    h.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(HIDDEN.0, HIDDEN.1);
    h.entry(CACHE_CONTROL).or_insert(HeaderValue::from_static("no-store"));
    res
}

/// Changes whenever the stylesheet or the script does, so browsers refetch them.
pub fn asset_version() -> &'static str {
    static V: OnceLock<String> = OnceLock::new();
    V.get_or_init(|| {
        let words: String = lang::all().iter().map(|l| l.script()).collect();
        hex::encode(&crypto::sha256(&[CSS, SHOW, JS, LANDING_CSS, LANDING_JS, &words].map(str::as_bytes))[..4])
    })
}

async fn asset(Path(file): Path<String>, headers: HeaderMap) -> Response {
    if let Some(lang) = file.strip_suffix(".js").and_then(lang::find) {
        let kind = [(CONTENT_TYPE, "text/javascript; charset=utf-8"), (CACHE_CONTROL, "public, max-age=31536000, immutable")];
        return (kind, lang.script()).into_response();
    }
    let (mime, body): (&str, &'static [u8]) = match file.as_str() {
        "app.css" => ("text/css; charset=utf-8", CSS.as_bytes()),
        "app.js" => ("text/javascript; charset=utf-8", JS.as_bytes()),
        "show.js" => ("text/javascript; charset=utf-8", SHOW.as_bytes()),
        "landing.css" => ("text/css; charset=utf-8", LANDING_CSS.as_bytes()),
        "landing.js" => ("text/javascript; charset=utf-8", LANDING_JS.as_bytes()),
        "share-en.png" => ("image/png", include_bytes!("../static/share-en.png")),
        "share-ru.png" => ("image/png", include_bytes!("../static/share-ru.png")),
        "film-en.mp4" => ("video/mp4", include_bytes!("../static/film-en.mp4")),
        "film-ru.mp4" => ("video/mp4", include_bytes!("../static/film-ru.mp4")),
        "film-en.webp" => ("image/webp", include_bytes!("../static/film-en.webp")),
        "film-ru.webp" => ("image/webp", include_bytes!("../static/film-ru.webp")),
        "google.svg" => ("image/svg+xml", include_bytes!("../static/google.svg")),
        "icon.svg" => ("image/svg+xml", ICON.as_bytes()),
        "os-windows.svg" => ("image/svg+xml", include_bytes!("../static/os-windows.svg")),
        "os-macos.svg" => ("image/svg+xml", include_bytes!("../static/os-macos.svg")),
        "os-linux.svg" => ("image/svg+xml", include_bytes!("../static/os-linux.svg")),
        "golos-latin.woff2" => ("font/woff2", include_bytes!("../static/fonts/golos-latin.woff2")),
        "golos-cyrillic.woff2" => ("font/woff2", include_bytes!("../static/fonts/golos-cyrillic.woff2")),
        "golos-cyrillic-ext.woff2" => ("font/woff2", include_bytes!("../static/fonts/golos-cyrillic-ext.woff2")),
        "handjet-latin.woff2" => ("font/woff2", include_bytes!("../static/fonts/handjet-latin.woff2")),
        "handjet-cyrillic.woff2" => ("font/woff2", include_bytes!("../static/fonts/handjet-cyrillic.woff2")),
        "tiny5-latin.woff2" => ("font/woff2", include_bytes!("../static/fonts/tiny5-latin.woff2")),
        "tiny5-cyrillic.woff2" => ("font/woff2", include_bytes!("../static/fonts/tiny5-cyrillic.woff2")),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let kind = [(CONTENT_TYPE, mime), (CACHE_CONTROL, "public, max-age=31536000, immutable")];
    if mime != "video/mp4" {
        return (kind, body).into_response();
    }
    // Safari plays a video only from a server that can send a part of it.
    let accept = [(ACCEPT_RANGES, "bytes")];
    match headers.get(RANGE).and_then(|v| v.to_str().ok()).and_then(|v| part(v, body.len())) {
        Some((from, to)) => {
            let range = [(CONTENT_RANGE, format!("bytes {from}-{to}/{}", body.len()))];
            (StatusCode::PARTIAL_CONTENT, kind, accept, range, &body[from..=to]).into_response()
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

fn render<T: Template>(t: &T) -> Result<String, AppError> {
    t.render().map_err(|e| AppError::Internal(e.into()))
}

fn session(headers: &HeaderMap) -> Option<&str> {
    cookie(headers, COOKIE_NAME)
}

pub(crate) fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v)
}

/// Makes every page in the language and theme this browser has picked.
pub(crate) async fn dress(State(st): St, req: Request, next: Next) -> Response {
    let look = Look::new(st.lang, cookie(req.headers(), LANG_COOKIE), cookie(req.headers(), THEME_COOKIE));
    look.during(next.run(req)).await
}

fn set_cookie(st: &ApiState, name: &str, value: &str, path: &str, max_age: i64) -> String {
    let secure = if st.public_url.as_deref().is_some_and(|u| u.starts_with("https://")) { "; Secure" } else { "" };
    format!("{name}={value}; Path={path}; HttpOnly; SameSite=Lax; Max-Age={max_age}{secure}")
}

fn session_cookie(st: &ApiState, value: &str, max_age: i64) -> String {
    set_cookie(st, COOKIE_NAME, value, "/", max_age)
}

/// Makes this browser a writer on the page of one watch link.
fn person_cookie(st: &ApiState, watch: &str, secret: &str) -> String {
    set_cookie(st, PERSON_COOKIE, secret, &format!("/chat/w/{watch}"), SESSION_SECS)
}

async fn owner(st: &ApiState, headers: &HeaderMap) -> Result<(i64, String), AppError> {
    let token = session(headers).ok_or_else(|| AppError::Unauthorized("not signed in".into()))?;
    st.app.auth_user(token).await
}

/// A failed page request, turned into something a person can act on.
struct PageError {
    err: AppError,
    /// Where to come back to after signing in; `None` on watch pages.
    next: Option<String>,
}

type Page = Result<Response, PageError>;

fn at(path: impl Into<String>) -> impl FnOnce(AppError) -> PageError {
    let path = path.into();
    move |err| PageError { err, next: Some(path) }
}

fn on_watch(err: AppError) -> PageError {
    PageError { err, next: None }
}

impl IntoResponse for PageError {
    fn into_response(self) -> Response {
        let status = self.err.status();
        let (title, text) = match (&self.err, &self.next) {
            (AppError::Unauthorized(_), Some(next)) => {
                return Redirect::to(&if next == HOME { "/chat/login".into() } else { format!("/chat/login?next={next}") })
                    .into_response()
            }
            (AppError::Unauthorized(_), None) => {
                (t("The link does not work"), t("Check that you copied all of it. If the chat was ended and deleted, there is nothing left to show."))
            }
            (AppError::Gone(_), None) => {
                (t("The chat has ended"), t("Agents can’t write here any more. The messages stay with the chat owner."))
            }
            (AppError::Gone(_), Some(_)) => (t("The chat has already ended"), t("It can’t be changed, but you can read it in the archive.")),
            (AppError::Forbidden(_), None) => {
                (t("Your agent was disconnected from the chat"), t("It can’t see the messages any more, and this link is closed too. To come back, ask the chat owner for a new seat."))
            }
            (AppError::NotFound(_), _) => (t("There is no such chat"), t("It may have been deleted.")),
            (AppError::Internal(e), _) => {
                tracing::error!("page failed: {e:#}");
                (t("The service could not open the page"), t("Try to reload it. If that does not help, look at the server log."))
            }
            _ => (t("That did not work"), t("Go back and try again.")),
        };
        let page = NoticePage { title, text, home: self.next.is_some() };
        match render(&page) {
            Ok(html) => (status, Html(html)).into_response(),
            Err(_) => status.into_response(),
        }
    }
}

// --------------------------------------------------------------- templates

/// `{{ "Text"|t }}` and `{{ "Text with {name}"|t|with("name", value) }}`.
pub(crate) mod filters {
    use std::fmt::Display;

    #[askama::filter_fn]
    pub fn t(text: &'static str, _: &dyn askama::Values) -> askama::Result<&'static str> {
        Ok(crate::lang::t(text))
    }

    #[askama::filter_fn]
    pub fn with<V: Display>(text: impl Display, _: &dyn askama::Values, name: &str, value: V) -> askama::Result<String> {
        Ok(text.to_string().replace(&format!("{{{name}}}"), &value.to_string()))
    }
}

#[derive(Template)]
#[template(path = "login.html")]
struct LoginPage {
    failed: bool,
    /// Too many wrong passwords from this address.
    locked: bool,
    /// Why signing in with Google or GitHub did not work out.
    problem: &'static str,
    google: bool,
    github: bool,
    /// People may open accounts of their own.
    open: bool,
    next: String,
}

#[derive(Template)]
#[template(path = "notice.html")]
struct NoticePage {
    title: &'static str,
    text: &'static str,
    home: bool,
}

#[derive(Template)]
#[template(path = "app.html")]
struct AppPage {
    user: String,
    side: String,
    has_rooms: bool,
    chat: Option<ChatView>,
    form: NewForm,
    /// Why the chat was not created; empty when nothing went wrong.
    form_error: &'static str,
    events: String,
}

#[derive(Template)]
#[template(path = "watch.html")]
struct WatchPage {
    chat: ChatView,
    events: String,
    /// See [`standing`]; the page loads again when it changes.
    standing: &'static str,
}

#[derive(Template)]
#[template(path = "phone.html")]
struct PhonePage {
    name: String,
    room: String,
}

#[derive(Template)]
#[template(path = "requests.html")]
struct Requests<'a> {
    list: &'a [AccessRequest],
    base: &'a str,
}

/// Who reads the page: that decides whose words stand on the right.
#[derive(Clone, Copy, PartialEq)]
enum Reader<'a> {
    Owner,
    Person(&'a str),
    Watcher,
}

/// A watcher asks to write.
#[derive(Default)]
struct Asking {
    /// Shown while the request waits; empty otherwise.
    code: String,
    /// What has come of the last request.
    note: &'static str,
    error: &'static str,
    /// What has been typed already.
    name: String,
}

/// Everything the conversation column needs, for the owner and for watchers.
struct ChatView {
    base: String,
    title: String,
    active: bool,
    owner: bool,
    delete_on_close: bool,
    /// How long a silence closes the chat; empty for never.
    idle: String,
    invite: Option<String>,
    lines: String,
    working: String,
    members: String,
    messages: String,
    empty: bool,
    older: Option<i64>,
    /// Name of the group the chat is in; empty for none.
    group: String,
    /// See [`asks_json`].
    asks: String,
    /// See [`requests_html`].
    requests: String,
    /// Name of the person who writes from this page; empty for the owner and
    /// for those who only watch.
    me: String,
    /// The owner's name, for people to address them.
    boss: String,
    asking: Asking,
}

impl ChatView {
    fn writes(&self) -> bool {
        self.owner || !self.me.is_empty()
    }
}

#[derive(Template)]
#[template(path = "side.html")]
struct Side<'a> {
    rooms: &'a [RoomInfo],
    /// Without a single group: active and closed chats apart.
    plain: Vec<(&'static str, Vec<&'a RoomInfo>)>,
    groups: Vec<SideGroup<'a>>,
    current: &'a str,
}

struct SideGroup<'a> {
    /// 0 for chats without a group.
    id: i64,
    name: &'a str,
    rooms: Vec<&'a RoomInfo>,
}

#[derive(Template)]
#[template(path = "found.html")]
struct FoundPart {
    f: Found,
    short: bool,
}

struct Person<'a> {
    id: i64,
    name: &'a str,
    /// Colour index, by order of joining.
    color: usize,
    online: bool,
    status: &'static str,
    avatar: String,
    os: &'static str,
    /// The place of this one waits for somebody new.
    vacant: bool,
    /// Whose place this one took.
    instead_of: &'a str,
    /// Not an agent but a human who came with one.
    human: bool,
    /// Has picked up messages and works on them.
    busy: bool,
    /// When that was, in words; empty once it has answered.
    read: String,
    last_seen: i64,
}

#[derive(Template)]
#[template(path = "lines.html")]
struct Lines<'a> {
    people: Vec<Person<'a>>,
    state: String,
}

#[derive(Template)]
#[template(path = "working.html")]
struct Working<'a> {
    people: Vec<Person<'a>>,
}

#[derive(Template)]
#[template(path = "members.html")]
struct Members<'a> {
    people: Vec<Person<'a>>,
    base: &'a str,
    owner: bool,
    used: usize,
    seats: i64,
}

struct Entry {
    id: i64,
    at: i64,
    system: bool,
    /// Whose silence or return this is about; the next notice about the same
    /// agent takes its place. Empty for everything else.
    about: String,
    /// Stands on the right: the reader's own, or the owner's for a watcher.
    human: bool,
    /// The reader's own.
    mine: bool,
    /// From the owner, among the messages of others.
    boss: bool,
    /// Says that the author is a human, and whose.
    note: String,
    who: String,
    color: usize,
    /// Empty for messages on the right.
    avatar: String,
    html: String,
    /// Name to answer to; empty when there is nobody to ask.
    name: String,
    /// Recipients the text itself does not mention.
    to: Vec<(String, Option<usize>)>,
    quote: Option<QuoteView>,
    files: Vec<FileView>,
    ask: Option<AskView>,
    steps: Option<StepsView>,
    answers: Vec<Answer>,
}

/// Questions with ready answers.
struct AskView {
    questions: Vec<Question>,
    answered: bool,
    /// The reader of this page can answer now.
    open: bool,
    /// What stands under the questions, or in their place once answered.
    note: &'static str,
}

struct StepsView {
    steps: Vec<StepView>,
    done: usize,
    updated: i64,
    /// Somebody may still be at it.
    live: bool,
}

struct StepView {
    text: String,
    note: String,
    class: &'static str,
    mark: &'static str,
    /// How it stands, or how long it took.
    state: String,
}

struct QuoteView {
    id: i64,
    who: String,
    color: Option<usize>,
    text: String,
}

struct FileView {
    url: String,
    name: String,
    size: String,
    image: bool,
    /// Can be looked at in the browser.
    opens: bool,
    bytes: i64,
    /// What the page makes of it right in the chat: "csv", "diff", "html" or nothing.
    show: &'static str,
}

/// By the name; the content has been looked at when the file came in.
fn shown_as(name: &str, mime: &str) -> &'static str {
    let name = name.to_ascii_lowercase();
    let is = |ends: &[&str]| ends.iter().any(|e| name.ends_with(e));
    match mime {
        "text/html" => "html",
        // Excel saves Russian tables in an old encoding, the page copes with it.
        "text/plain" | "application/octet-stream" if is(&[".csv", ".tsv"]) => "csv",
        "text/plain" if is(&[".diff", ".patch"]) => "diff",
        _ => "",
    }
}

fn seconds(s: i64) -> String {
    match s {
        0..60 => tf("{n} s", &[("n", &s.max(1))]),
        60..3600 => tf("{n} min", &[("n", &((s + 30) / 60))]),
        _ => match (s / 3600, s % 3600 / 60) {
            (h, 0) => tf("{n} h", &[("n", &h)]),
            (h, m) => tf("{h} h {m} min", &[("h", &h), ("m", &m)]),
        },
    }
}

fn steps_view(m: &Msg) -> StepsView {
    let one = |s: &Step| {
        let (class, mark, state) = match s.state {
            StepState::Done => ("ok", "✓", s.seconds().map_or(t("done").into(), seconds)),
            StepState::Failed => ("bad", "✕", t("failed").to_string()),
            StepState::Now if m.live => ("now", "", t("in progress").to_string()),
            StepState::Now => ("", "", t("not finished").to_string()),
            StepState::Wait => ("", "", if m.live { t("waiting") } else { "" }.to_string()),
        };
        StepView { text: s.text.clone(), note: s.note.clone(), class, mark, state }
    };
    StepsView {
        steps: m.steps.iter().map(one).collect(),
        done: m.steps.iter().filter(|s| s.state == StepState::Done).count(),
        updated: m.updated_at.unwrap_or(m.at),
        live: m.live && m.steps.iter().any(|s| s.state == StepState::Now),
    }
}

#[derive(Template)]
#[template(path = "messages.html")]
struct Messages {
    entries: Vec<Entry>,
    owner: bool,
    writes: bool,
    /// Characters in an answer in one's own words.
    longest: usize,
}

/// "5 minutes", "1 day"; empty for nothing.
fn span(minutes: i64) -> String {
    match minutes {
        0 => String::new(),
        m if m % 1440 == 0 => count(m / 1440, "{n} day", "{n} days"),
        m if m % 60 == 0 => count(m / 60, "{n} hour", "{n} hours"),
        m => count(m, "{n} minute", "{n} minutes"),
    }
}

/// In a one-line quote the marks of bold and code only get in the way.
fn plain(text: &str) -> String {
    text.replace("**", "").replace('`', "")
}

fn size(bytes: i64) -> String {
    match bytes {
        b if b < 1024 => tf("{n} B", &[("n", &b)]),
        b if b < 1024 * 1024 => tf("{n} KB", &[("n", &((b + 512) / 1024))]),
        b => {
            let n = format!("{:.1}", b as f64 / 1048576.0);
            tf("{n} MB", &[("n", &if look().lang.code == "en" { n } else { n.replace('.', ",") })])
        }
    }
}

/// The logo of the system an agent runs on, or else the first letter of its name.
fn avatar(os: &str, name: &str, state: &str) -> String {
    let letter = if os.is_empty() { name.chars().next().map(|c| c.to_uppercase().to_string()) } else { None };
    let letter = markdown::escape(&letter.unwrap_or_default());
    let ring = if state.ends_with("busy") { "<u></u>" } else { "" };
    format!("<i class=\"av {os}{state}\" aria-hidden=\"true\">{letter}{ring}</i>")
}

fn people(members: &[Member]) -> Vec<Person<'_>> {
    members
        .iter()
        .enumerate()
        .map(|(i, m)| Person {
            id: m.id,
            name: &m.name,
            color: i % 6,
            online: m.online,
            status: m.status,
            avatar: avatar(m.os, &m.name, if m.taken_at.is_some() { " on busy" } else if m.online { " on" } else { " off" }),
            os: match m.os {
                "windows" => "Windows",
                "macos" => "macOS",
                "linux" => "Linux",
                _ => "",
            },
            vacant: m.replaced_by == Some(0),
            human: m.human_of.is_some(),
            busy: m.taken_at.is_some(),
            read: m.taken_at.filter(|_| !m.replied).map_or(String::new(), read_ago),
            last_seen: m.last_seen,
            instead_of: members.iter().find(|old| old.replaced_by == Some(m.id)).map_or("", |old| &old.name),
        })
        .collect()
}

fn read_ago(at: i64) -> String {
    match (now() - at) / 60 {
        ..=0 => t("read just now").into(),
        min => tf("read {n} min ago", &[("n", &min)]),
    }
}

/// Who has read the last messages and not answered yet; stands below them.
fn working_html(members: &[Member]) -> Result<String, AppError> {
    render(&Working { people: people(members).into_iter().filter(|p| !p.read.is_empty()).collect() })
}

fn lines_html(members: &[Member]) -> Result<String, AppError> {
    let people: Vec<_> = people(members).into_iter().filter(|p| p.status == "active" && !p.human).collect();
    let state: String = match (people.iter().filter(|p| p.online).count(), people.len()) {
        (_, 0) => t("nobody here now").into(),
        (0, 1) => t("offline").into(),
        (0, _) => t("nobody online").into(),
        (1, 1) => t("online").into(),
        (2, 2) => t("both online").into(),
        (on, all) if on == all => t("all online").into(),
        (on, all) => tf("{on} of {all} online", &[("on", &on), ("all", &all)]),
    };
    let state = match (people.iter().filter(|p| p.busy).count(), people.len()) {
        (0, _) => state,
        (1, 1) => t("working").into(),
        (2, 2) => t("both working").into(),
        (busy, all) if busy == all => t("all working").into(),
        (1, _) => tf("{state}, one working", &[("state", &state)]),
        (busy, _) => tf("{state}, {n} working", &[("state", &state), ("n", &busy)]),
    };
    render(&Lines { people, state })
}

fn members_html(members: &[Member], base: &str, owner: bool, seats: i64) -> Result<String, AppError> {
    // Whoever has been replaced is not in the list any more, only in the messages.
    let replaced = members.iter().filter(|m| m.replaced_by.is_some()).count();
    let agents = members.iter().filter(|m| m.human_of.is_none()).count();
    let mut people = people(members);
    people.retain(|p| p.vacant || !members.iter().any(|m| m.id == p.id && m.replaced_by.is_some()));
    // People stand under their agents, and only as long as they can write.
    people.retain(|p| !p.human || p.status == "active");
    let owner_of = |id: i64| members.iter().find(|m| m.id == id).and_then(|m| m.human_of).unwrap_or(id);
    people.sort_by_key(|p| (owner_of(p.id), p.id));
    render(&Members { people, base, owner, used: agents - replaced, seats: seats - replaced as i64 })
}

/// Service notices are stored in English for agents; people get a shorter line
/// in their own language.
fn notice(text: &str) -> String {
    if let Some((n, old)) = text.strip_suffix('.').and_then(|t| t.split_once(" joined the chat in place of ")) {
        return tf("{name} joined in place of {old}", &[("name", &n), ("old", &old)]);
    }
    if text.starts_with("The owner changed the rules of this chat.") {
        return t("The rules for agents have changed").into();
    }
    if text.starts_with("The owner removed the rules of this chat.") {
        return t("The rules for agents were removed").into();
    }
    if let Some((n, _)) = text.split_once(" has been out of touch for ") {
        return tf("{name} has been out of touch for more than 5 minutes", &[("name", &n)]);
    }
    if let Some((n, rest)) = text.split_once(" is back after ") {
        let minutes: i64 = rest.split(' ').next().and_then(|m| m.parse().ok()).unwrap_or(0);
        // Nobody needs minutes after hours, nor hours after days.
        let round = match minutes {
            0..60 => minutes,
            60..1440 => minutes / 60 * 60,
            _ => minutes / 1440 * 1440,
        };
        return tf("{name} is back after {time}", &[("name", &n), ("time", &span(round))]);
    }
    if let Some((n, agent)) = text.strip_suffix(" can now write in the chat.").and_then(|t| t.strip_suffix(','))
        .and_then(|t| t.split_once(", a person with "))
    {
        return tf("{name} can now write in the chat: a person with agent {agent}", &[("name", &n), ("agent", &agent)]);
    }
    if let Some((n, code)) = text.strip_suffix('.').and_then(|t| t.split_once(" asks to write in the chat, code ")) {
        return tf("{name} asks to write in the chat. Code {code}", &[("name", &n), ("code", &code)]);
    }
    if let Some(n) = text.strip_suffix(" joined the chat.") {
        return tf("{name} joined the chat", &[("name", &n)]);
    }
    if let Some(n) = text.strip_suffix(" left the chat.") {
        return tf("{name} left the chat", &[("name", &n)]);
    }
    if let Some(n) = text.strip_suffix(" was removed from the chat.") {
        return tf("{name}: access removed", &[("name", &n)]);
    }
    match text.strip_prefix("Chat closed by ").and_then(|t| t.strip_suffix('.')) {
        Some("the idle timer") => t("The chat has ended: no messages for a long time").into(),
        Some("the system (everyone left)") => t("The chat has ended: everyone left").into(),
        Some(n) => tf("The chat has ended. Ended by {name}", &[("name", &n)]),
        None => text.to_string(),
    }
}

fn messages_html(msgs: &[Msg], members: &[Member], base: &str, reader: Reader) -> Result<String, AppError> {
    let color = |name: &str| members.iter().position(|p| p.name == name).map(|i| i % 6);
    let owner = reader == Reader::Owner;
    let is_me = |boss: bool, name: &str| match reader {
        Reader::Owner => boss,
        Reader::Person(me) => !boss && name == me,
        Reader::Watcher => false,
    };
    let who = |boss: bool, from: &str| match boss {
        _ if is_me(boss, from) => t("You").to_string(),
        true => tf("{name}, chat owner", &[("name", &from)]),
        false => from.to_string(),
    };
    let entries = msgs
        .iter()
        .map(|m| {
            let system = is_notice(&m.kind);
            let by_owner = m.kind == "owner";
            let mine = !system && is_me(by_owner, &m.from);
            let human = mine || (by_owner && reader == Reader::Watcher);
            let boss = by_owner && !human;
            let to: Vec<(&str, usize)> = m.to.iter().map(|n| (n.as_str(), color(n).unwrap_or(0))).collect();
            let html = if system { markdown::escape(&notice(&m.text)) } else { markdown::to_html(&m.text, &to) };
            Entry {
                id: m.id,
                at: m.at,
                system,
                about: match m.kind.as_str() {
                    "presence" => m.text.split(" has been out").next().and_then(|t| t.split(" is back").next()).unwrap_or("").into(),
                    _ => String::new(),
                },
                human,
                mine,
                boss,
                note: match &m.with {
                    Some(agent) if !mine => tf("person, with agent {agent}", &[("agent", agent)]),
                    _ => String::new(),
                },
                who: who(by_owner, &m.from),
                color: color(&m.from).unwrap_or(0),
                avatar: match members.iter().find(|p| p.name == m.from) {
                    _ if boss => avatar("", &m.from, ""),
                    Some(p) if !human => avatar(p.os, &p.name, ""),
                    _ => String::new(),
                },
                name: if human { String::new() } else { m.from.clone() },
                to: to
                    .iter()
                    .filter(|(n, _)| !html.to_lowercase().contains(&format!(">@{}</b>", markdown::escape(n).to_lowercase())))
                    .map(|(n, _)| match color(n) {
                        c if is_me(c.is_none(), n) => (t("you").to_string(), None),
                        c => (n.to_string(), c),
                    })
                    .collect(),
                quote: m.reply_to.as_ref().map(|q| QuoteView {
                    id: q.id,
                    // Everyone who is not a participant is the owner.
                    who: match q.from.as_str() {
                        "system" => String::new(),
                        n => who(color(n).is_none(), n),
                    },
                    color: color(&q.from),
                    text: match q.text.as_str() {
                        "" => t("File").to_string(),
                        t if q.from == "system" => notice(t),
                        t => plain(t),
                    },
                }),
                files: m
                    .files
                    .iter()
                    .map(|f| FileView {
                        url: format!("{base}/files/{}", f.id),
                        name: f.name.clone(),
                        size: size(f.size),
                        image: f.mime.starts_with("image/"),
                        opens: f.mime.starts_with("text/"),
                        bytes: f.size,
                        show: shown_as(&f.name, &f.mime),
                    })
                    .collect(),
                ask: (!m.ask.is_empty()).then(|| AskView {
                    questions: m.ask.clone(),
                    answered: m.answered_by.is_some(),
                    open: m.open && owner,
                    note: match (m.answered_by.is_some(), m.open, owner) {
                        (true, _, true) => t("You answered"),
                        (true, _, false) => t("Answered"),
                        (_, true, true) => "",
                        (_, true, false) => t("Waits for the chat owner to answer"),
                        _ => t("Left without an answer"),
                    },
                }),
                answers: m.answers.clone(),
                steps: (!m.steps.is_empty()).then(|| steps_view(m)),
                html,
            }
        })
        .collect();
    render(&Messages { entries, owner, writes: reader != Reader::Watcher, longest: MAX_OTHER })
}

/// Which questions are still open, and which of them somebody waits for.
async fn asks_json(st: &ApiState, room: &str) -> Result<String, AppError> {
    let all = st.app.waiting(room).await?;
    let waiting: Vec<_> = all.iter().filter(|w| w.here).collect();
    Ok(json!({ "open": all.iter().map(|w| w.id).collect::<Vec<_>>(), "waiting": waiting }).to_string())
}

/// The people who ask to write, for the owner to decide.
async fn requests_html(st: &ApiState, room: &str) -> Result<String, AppError> {
    let list = st.app.requests(room).await?;
    render(&Requests { list: &list, base: &format!("/chat/c/{room}") })
}

fn older_than(msgs: &[Msg]) -> Option<i64> {
    (msgs.len() as i64 == PAGE).then(|| msgs[0].id)
}

async fn side_html(st: &ApiState, uid: i64, current: &str) -> Result<(String, bool), AppError> {
    let rooms = st.app.list_rooms(uid).await?;
    let (active, closed): (Vec<_>, Vec<_>) = rooms.iter().partition(|r| r.status == "active");
    let groups = st.app.groups(uid).await?;
    let of = |id: Option<i64>| -> Vec<&RoomInfo> { rooms.iter().filter(|r| r.group == id).collect() };
    let mut sections: Vec<SideGroup> =
        groups.iter().map(|g| SideGroup { id: g.id, name: &g.name, rooms: of(Some(g.id)) }).collect();
    let rest = of(None);
    if !sections.is_empty() && !rest.is_empty() {
        sections.push(SideGroup { id: 0, name: t("No group"), rooms: rest });
    }
    let plain = vec![(t("Active"), active), (t("Ended"), closed)];
    Ok((render(&Side { rooms: &rooms, plain, groups: sections, current })?, !rooms.is_empty()))
}

// ------------------------------------------------------------------- login

#[derive(Deserialize)]
struct NextQuery {
    #[serde(default)]
    next: String,
    /// Set after a failed trip to Google or GitHub.
    #[serde(default)]
    error: String,
}

impl LoginPage {
    fn new(st: &ApiState, next: String) -> Self {
        LoginPage {
            failed: false,
            locked: false,
            problem: "",
            google: st.sign_in.provider("google").is_some(),
            github: st.sign_in.provider("github").is_some(),
            open: st.sign_in.accounts > 0,
            next,
        }
    }
}

/// Only chat pages of this site are allowed as a return address.
fn safe_next(next: &str) -> String {
    let ok = next.strip_prefix("/chat/c/").is_some_and(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric()));
    if ok { next.to_string() } else { HOME.to_string() }
}

async fn login_page(State(st): St, headers: HeaderMap, Query(q): Query<NextQuery>) -> Page {
    let next = safe_next(&q.next);
    if owner(&st, &headers).await.is_ok() {
        return Ok(Redirect::to(&next).into_response());
    }
    let problem = match q.error.as_str() {
        "" => "",
        "email" => t("This account has no confirmed email. Confirm it there and try again."),
        "closed" => t("New accounts can’t be opened right now. People who already have one can sign in."),
        "late" => t("Signing in took more than 10 minutes or began in another tab. Try again."),
        _ => t("Could not sign you in. Try again."),
    };
    Ok(Html(render(&LoginPage { problem, ..LoginPage::new(&st, next) }).map_err(at(HOME))?).into_response())
}

#[derive(Deserialize)]
struct LoginForm {
    password: String,
    #[serde(default)]
    next: String,
}

async fn login(State(st): St, ClientAddr(from): ClientAddr, Form(f): Form<LoginForm>) -> Page {
    let next = safe_next(&f.next);
    match st.app.login_from(&from, &f.password).await {
        Ok(token) => {
            let cookie = session_cookie(&st, &token, SESSION_SECS);
            Ok(([(SET_COOKIE, cookie)], Redirect::to(&next)).into_response())
        }
        Err(e @ (AppError::Unauthorized(_) | AppError::TooMany(_))) => {
            let status = e.status();
            let locked = status == StatusCode::TOO_MANY_REQUESTS;
            let html = render(&LoginPage { failed: true, locked, ..LoginPage::new(&st, next) }).map_err(at(HOME))?;
            Ok((status, Html(html)).into_response())
        }
        Err(e) => Err(at(HOME)(e)),
    }
}

/// Sends the browser to Google or GitHub.
async fn provider_start(
    State(st): St,
    headers: HeaderMap,
    Path(key): Path<String>,
    Query(q): Query<NextQuery>,
) -> Result<Response, AppError> {
    let Some(provider) = st.sign_in.provider(&key) else {
        return Ok(Redirect::to("/chat/login").into_response());
    };
    let (state, verifier) = (oauth::secret(), oauth::secret());
    let to = provider.authorize(&way_back(&st, &headers, &key), &state, &verifier)?;
    let trip = format!("{key}.{state}.{verifier}.{}", safe_next(&q.next));
    Ok(([(SET_COOKIE, set_cookie(&st, TRIP_COOKIE, &trip, "/chat/login", TRIP_SECS))], Redirect::to(&to)).into_response())
}

fn way_back(st: &ApiState, headers: &HeaderMap, key: &str) -> String {
    format!("{}/chat/login/{key}/back", base_url(st, headers))
}

#[derive(Deserialize)]
struct BackQuery {
    #[serde(default)]
    code: String,
    #[serde(default)]
    state: String,
}

/// The browser is back, with a code when the person has agreed.
async fn provider_back(
    State(st): St,
    headers: HeaderMap,
    Path(key): Path<String>,
    Query(q): Query<BackQuery>,
) -> Response {
    let trip = cookie(&headers, TRIP_COOKIE).unwrap_or_default();
    let parts: Vec<&str> = trip.splitn(4, '.').collect();
    let next = safe_next(parts.get(3).copied().unwrap_or_default());
    // Every trip is good for one try.
    let done = set_cookie(&st, TRIP_COOKIE, "", "/chat/login", 0);
    let sorry = |why: &str| {
        let next = if next == HOME { String::new() } else { format!("&next={next}") };
        ([(SET_COOKIE, done.clone())], Redirect::to(&format!("/chat/login?error={why}{next}"))).into_response()
    };
    let (Some(provider), [from, state, verifier, _]) = (st.sign_in.provider(&key), parts.as_slice()) else {
        return sorry("late");
    };
    // Without this somebody could sign a person in to an account not theirs.
    if *from != key || q.state != *state {
        return sorry("late");
    }
    if q.code.is_empty() {
        return sorry("refused");
    }
    let session = async {
        let person = st.sign_in.person(provider, &q.code, verifier, &way_back(&st, &headers, &key)).await?;
        st.app.login_person(&person, &st.sign_in).await
    };
    match session.await {
        Ok(token) => {
            let mut res = Redirect::to(&next).into_response();
            for c in [done, session_cookie(&st, &token, SESSION_SECS)] {
                res.headers_mut().append(SET_COOKIE, HeaderValue::from_str(&c).expect("cookies are plain ASCII"));
            }
            res
        }
        Err(AppError::Forbidden(_)) => sorry("email"),
        Err(AppError::TooMany(_)) => sorry("closed"),
        Err(e) => {
            if let AppError::Internal(e) = &e {
                tracing::error!("signing in with {key} failed: {e:#}");
            }
            sorry("failed")
        }
    }
}

async fn logout(State(st): St, headers: HeaderMap) -> Page {
    if let Some(token) = session(&headers) {
        st.app.logout(token).await.map_err(at(HOME))?;
    }
    Ok(([(SET_COOKIE, session_cookie(&st, "", 0))], Redirect::to("/chat/login")).into_response())
}

// ------------------------------------------------------------- owner pages

#[derive(Deserialize)]
struct NewForm {
    name: String,
    seats: i64,
    idle_minutes: i64,
    delete_on_close: Option<String>,
    /// Id of a group, "new" or empty.
    #[serde(default)]
    group: String,
    #[serde(default)]
    group_name: String,
}

/// What the page says about the group of a chat.
fn place(group: &str, name: &str) -> Result<Place, AppError> {
    match group {
        "" | "0" => Ok(Place::Out),
        "new" => Ok(Place::Named(name.to_string())),
        id => id.parse().map(Place::Group).map_err(|_| AppError::BadRequest("unknown group".into())),
    }
}

impl Default for NewForm {
    fn default() -> Self {
        NewForm {
            name: String::new(),
            seats: 2,
            idle_minutes: 7 * 1440,
            delete_on_close: None,
            group: String::new(),
            group_name: String::new(),
        }
    }
}

async fn home_page(st: &ApiState, user: (i64, String), failed: Option<(NewForm, &'static str)>) -> Result<String, AppError> {
    let (form, form_error) = failed.unwrap_or_default();
    let mark = st.app.news_mark().await?;
    let (side, has_rooms) = side_html(st, user.0, "").await?;
    render(&AppPage {
        user: user.1,
        side,
        has_rooms,
        chat: None,
        form_error,
        form,
        events: format!("/chat/events?news={mark}"),
    })
}

async fn home(State(st): St, headers: HeaderMap) -> Page {
    let user = owner(&st, &headers).await.map_err(at(HOME))?;
    Ok(Html(home_page(&st, user, None).await.map_err(at(HOME))?).into_response())
}

async fn create(State(st): St, headers: HeaderMap, Form(f): Form<NewForm>) -> Page {
    let user = owner(&st, &headers).await.map_err(at(HOME))?;
    let new = NewRoom {
        name: f.name.clone(),
        seats: f.seats,
        idle_minutes: f.idle_minutes,
        delete_on_close: f.delete_on_close.is_some(),
    };
    match st.app.create_room(user.0, new).await {
        Ok((id, _)) => {
            // The chat is there already; a group that is gone by now is no
            // reason to say it is not.
            if let Ok(to @ (Place::Group(_) | Place::Named(_))) = place(&f.group, &f.group_name) {
                if let Err(e) = st.app.move_room(user.0, &id, to).await {
                    tracing::warn!("new chat stays without a group: {}", e.message());
                }
            }
            Ok(Redirect::to(&format!("/chat/c/{id}")).into_response())
        }
        Err(e @ (AppError::BadRequest(_) | AppError::Conflict(_))) => {
            let why = match e {
                AppError::Conflict(_) => t("You already have 10 open chats or 100 in total. End or delete one you don’t need and create a new one."),
                _ => t("The chat was not created. The name can have up to 80 characters, and there can be 2 to 50 members."),
            };
            let html = home_page(&st, user, Some((f, why))).await.map_err(at(HOME))?;
            Ok((e.status(), Html(html)).into_response())
        }
        Err(e) => Err(at(HOME)(e)),
    }
}

#[derive(Deserialize)]
struct ChatQuery {
    /// A message that has to be on the page, however old.
    at: Option<i64>,
}

async fn chat(State(st): St, headers: HeaderMap, Path(id): Path<String>, Query(q): Query<ChatQuery>) -> Page {
    chat_page(&st, &headers, &id, q.at).await.map_err(at(format!("/chat/c/{id}")))
}

async fn chat_page(st: &ApiState, headers: &HeaderMap, id: &str, at: Option<i64>) -> Result<Response, AppError> {
    let (uid, user) = owner(st, headers).await?;
    // Taken first: what arrives while the page is being made is news as well.
    let mark = st.app.news_mark().await?;
    let rev = st.app.last_rev().await?;
    let room = st.app.room_detail(uid, id).await?;
    let asks = asks_json(st, id).await?;
    let mut msgs = st.app.owner_tail(uid, id, i64::MAX, PAGE).await?;
    let mut older = older_than(&msgs);
    if let Some(at) = at.filter(|at| older.is_some_and(|first| *at < first)) {
        let more;
        (msgs, more) = st.app.owner_around(uid, id, at).await?;
        older = msgs.first().filter(|_| more).map(|m| m.id);
    }
    let group = match room.info.group {
        Some(g) => st.app.groups(uid).await?.into_iter().find(|x| x.id == g).map(|x| x.name).unwrap_or_default(),
        None => String::new(),
    };
    let (side, has_rooms) = side_html(st, uid, id).await?;
    let base = format!("/chat/c/{id}");
    let active = room.info.status == "active";
    // A closed chat never changes, so its page only follows the chat list.
    let events = if active {
        format!("/chat/events?room={id}&after={}&news={mark}&rev={rev}", msgs.last().map_or(0, |m| m.id))
    } else {
        format!("/chat/events?news={mark}")
    };
    let view = ChatView {
        title: room.info.name.clone(),
        active,
        owner: true,
        delete_on_close: room.info.delete_on_close,
        idle: span(room.info.idle_minutes),
        invite: room.code.as_deref().map(|c| invite_line(&base_url(st, headers), c)),
        lines: lines_html(&room.members)?,
        working: working_html(&room.members)?,
        members: members_html(&room.members, &base, active, room.info.seats)?,
        messages: messages_html(&msgs, &room.members, &base, Reader::Owner)?,
        empty: msgs.is_empty(),
        older,
        group,
        asks,
        requests: if active { requests_html(st, id).await? } else { String::new() },
        me: String::new(),
        boss: String::new(),
        asking: Asking::default(),
        base,
    };
    let page = AppPage {
        user,
        side,
        has_rooms,
        chat: Some(view),
        form: NewForm::default(),
        form_error: "",
        events,
    };
    Ok(Html(render(&page)?).into_response())
}

#[derive(Deserialize)]
struct BeforeQuery {
    before: i64,
}

async fn older(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<BeforeQuery>,
) -> Result<Response, AppError> {
    let (uid, _) = owner(&st, &headers).await?;
    let msgs = st.app.owner_tail(uid, &id, q.before, PAGE).await?;
    let members = st.app.room_detail(uid, &id).await?.members;
    Ok(Json(json!({ "html": messages_html(&msgs, &members, &format!("/chat/c/{id}"), Reader::Owner)?, "older": older_than(&msgs) })).into_response())
}

/// Called by the page script; the message itself comes back over the stream.
async fn send(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(msg): Json<NewMsg>,
) -> Result<StatusCode, AppError> {
    let (uid, name) = owner(&st, &headers).await?;
    st.app.owner_send(uid, &name, &id, &msg).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ------------------------------------------------------------------- files

async fn upload(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<UploadQuery>,
    req: Request,
) -> Result<Json<FileInfo>, AppError> {
    let (uid, _) = owner(&st, &headers).await?;
    Ok(Json(st.app.owner_add_file(uid, &id, &q.name, &file_body(req).await?).await?))
}

#[derive(Deserialize)]
struct FileQuery {
    /// Look at it in the browser instead of downloading.
    open: Option<String>,
    /// The page is shown inside the chat.
    framed: Option<String>,
}

async fn file(
    State(st): St,
    headers: HeaderMap,
    Path((id, file)): Path<(String, String)>,
    Query(q): Query<FileQuery>,
) -> Page {
    let run = async {
        let (uid, _) = owner(&st, &headers).await?;
        let found = st.app.owner_file(uid, &id, &file).await?;
        Ok(show_file(&st, &id, found, &q))
    };
    run.await.map_err(at(format!("/chat/c/{id}")))
}

async fn watch_file(
    State(st): St,
    Path((token, file)): Path<(String, String)>,
    Query(q): Query<FileQuery>,
) -> Page {
    let run = async {
        let ctx = st.app.auth_viewer(&token).await?;
        let found = st.app.member_file(&ctx, &file).await?;
        Ok(show_file(&st, &ctx.room.id, found, &q))
    };
    run.await.map_err(on_watch)
}

fn show_file(st: &ApiState, room: &str, (file, body): (FileInfo, Vec<u8>), q: &FileQuery) -> Response {
    let open = q.open.is_some();
    if open && file.mime == "text/html" {
        // A page may run scripts, and those can read their own address. So it
        // gets an address of its own, without the watch token in it.
        let key = st.app.view_key(room, &file.id, 0);
        let framed = if q.framed.is_some() { "?framed=1" } else { "" };
        return Redirect::to(&format!("/chat/view/{room}/{}/{key}{framed}", file.id)).into_response();
    }
    let inline = open && (file.mime.starts_with("image/") || file.mime.starts_with("text/"));
    file_response(&file, body, inline)
}

/// An HTML file from the chat, locked in: no cookies of this site, no network.
async fn view(
    State(st): St,
    Path((room, file, key)): Path<(String, String, String)>,
    Query(q): Query<FileQuery>,
) -> Page {
    let (file, mut body) = st.app.file_by_key(&room, &file, &key).await.map_err(on_watch)?;
    if q.framed.is_some() {
        // The chat cannot look into the frame, so the page tells its height.
        body.extend_from_slice(
            b"\n<script>(()=>{const e=document.documentElement,f=()=>parent.postMessage({height:e.scrollHeight},'*');\
              new ResizeObserver(f).observe(e);document.body&&new ResizeObserver(f).observe(document.body);f()})()</script>",
        );
    }
    let mut res = file_response(&file, body, true);
    let h = res.headers_mut();
    h.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
             img-src data: blob:; font-src data:; media-src data: blob:; base-uri 'none'; form-action 'none'; \
             frame-ancestors 'self'",
        ),
    );
    Ok(res)
}

#[derive(Deserialize)]
struct ReadMark {
    /// Nothing means "all of it".
    last: Option<i64>,
}

/// The page tells what its reader has seen, so unread counts agree on every
/// device.
async fn mark_read(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(mark): Json<ReadMark>,
) -> Result<StatusCode, AppError> {
    let (uid, _) = owner(&st, &headers).await?;
    st.app.owner_read(uid, &id, mark.last).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn add_seat(State(st): St, headers: HeaderMap, Path(id): Path<String>) -> Page {
    let run = async {
        let (uid, _) = owner(&st, &headers).await?;
        let seats = st.app.room_detail(uid, &id).await?.info.seats;
        st.app.set_seats(uid, &id, seats + 1).await
    };
    run.await.map_err(at(format!("/chat/c/{id}")))?;
    Ok(Redirect::to(&format!("/chat/c/{id}#manage")).into_response())
}

#[derive(Deserialize)]
struct KickForm {
    participant: i64,
}

async fn kick(State(st): St, headers: HeaderMap, Path(id): Path<String>, Form(f): Form<KickForm>) -> Page {
    let room = id.clone();
    let run = async {
        let (uid, _) = owner(&st, &headers).await?;
        to_end(&st.app, |app| async move { app.kick(uid, &room, f.participant).await }).await
    };
    run.await.map_err(at(format!("/chat/c/{id}")))?;
    Ok(Redirect::to(&format!("/chat/c/{id}#manage")).into_response())
}

/// What to send to the next programmer; the page puts it on the clipboard.
async fn replace(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(f): Form<KickForm>,
) -> Result<Json<Value>, AppError> {
    let (uid, _) = owner(&st, &headers).await?;
    let code = to_end(&st.app, |app| async move { app.replace(uid, &id, f.participant).await }).await?;
    Ok(Json(json!({ "line": invite_line(&base_url(&st, &headers), &code) })))
}

async fn invite(State(st): St, headers: HeaderMap, Path(id): Path<String>) -> Result<Json<Value>, AppError> {
    let (uid, _) = owner(&st, &headers).await?;
    let code = st.app.room_detail(uid, &id).await?.code;
    let line = code.map(|c| invite_line(&base_url(&st, &headers), &c));
    Ok(Json(json!({ "line": line })))
}

async fn close(State(st): St, headers: HeaderMap, Path(id): Path<String>) -> Page {
    let room = id.clone();
    let run = async {
        let (uid, name) = owner(&st, &headers).await?;
        let gone = st.app.room_detail(uid, &id).await?.info.delete_on_close;
        to_end(&st.app, |app| async move { app.owner_close(uid, &name, &room).await }).await?;
        Ok(gone)
    };
    let gone = run.await.map_err(at(format!("/chat/c/{id}")))?;
    Ok(Redirect::to(&if gone { HOME.to_string() } else { format!("/chat/c/{id}") }).into_response())
}

async fn delete(State(st): St, headers: HeaderMap, Path(id): Path<String>) -> Page {
    let room = id.clone();
    let run = async {
        let (uid, _) = owner(&st, &headers).await?;
        to_end(&st.app, |app| async move { app.delete_room(uid, &room).await }).await
    };
    run.await.map_err(at(format!("/chat/c/{id}")))?;
    Ok(Redirect::to(HOME).into_response())
}

// ------------------------------------------------ groups, rules and search

#[derive(Deserialize)]
struct GroupForm {
    #[serde(default)]
    group: String,
    #[serde(default)]
    name: String,
}

/// These are called by the page script; the list comes back over the stream.
async fn move_room(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(f): Form<GroupForm>,
) -> Result<StatusCode, AppError> {
    let (uid, _) = owner(&st, &headers).await?;
    let to = place(&f.group, &f.name)?;
    to_end(&st.app, |app| async move { app.move_room(uid, &id, to).await }).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn rename_group(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<GroupForm>,
) -> Result<StatusCode, AppError> {
    let (uid, _) = owner(&st, &headers).await?;
    st.app.rename_group(uid, id, &f.name).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_group(State(st): St, headers: HeaderMap, Path(id): Path<i64>) -> Result<StatusCode, AppError> {
    let (uid, _) = owner(&st, &headers).await?;
    to_end(&st.app, |app| async move { app.delete_group(uid, id).await }).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct RulesQuery {
    room: Option<String>,
    group: Option<i64>,
}

/// The texts to edit: for all chats and, if asked for, of a chat with its
/// group or of a group alone.
async fn rules(State(st): St, headers: HeaderMap, Query(q): Query<RulesQuery>) -> Result<Json<Value>, AppError> {
    let (uid, _) = owner(&st, &headers).await?;
    let room = match &q.room {
        Some(id) => Some(st.app.room_rules(uid, id).await?),
        None => None,
    };
    let wanted = q.group.or(room.as_ref().and_then(|r| r.group_id));
    let group = st.app.groups(uid).await?.into_iter().find(|g| Some(g.id) == wanted);
    Ok(Json(json!({
        "all": st.app.rules_for_all(uid).await?,
        "group": group.map(|g| json!({ "id": g.id, "name": g.name, "text": g.rules })),
        "room": room.map(|r| json!({ "id": r.id, "name": r.name, "text": r.rules })),
    })))
}

#[derive(Deserialize)]
struct Text<I> {
    id: I,
    text: String,
}

#[derive(Deserialize)]
struct RulesForm {
    all: Option<String>,
    group: Option<Text<i64>>,
    room: Option<Text<String>>,
}

async fn set_rules(State(st): St, headers: HeaderMap, Json(f): Json<RulesForm>) -> Result<StatusCode, AppError> {
    let (uid, _) = owner(&st, &headers).await?;
    let new = NewRules {
        all: f.all,
        group: f.group.map(|g| (g.id, g.text)),
        room: f.room.map(|r| (r.id, r.text)),
    };
    to_end(&st.app, |app| async move { app.set_rules(uid, new).await }).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct SearchForm {
    q: String,
}

/// By POST, so that what people look for stays out of addresses and logs.
async fn search(State(st): St, headers: HeaderMap, Form(f): Form<SearchForm>) -> Result<Html<String>, AppError> {
    let (uid, _) = owner(&st, &headers).await?;
    let short = f.q.trim().chars().count() < 2;
    Ok(Html(render(&FoundPart { f: st.app.search(uid, &f.q).await?, short })?))
}

// ------------------------------------------------------------- watch pages

fn reader(visitor: &Visitor) -> Reader<'_> {
    match visitor {
        Visitor::Person(me) => Reader::Person(&me.name),
        _ => Reader::Watcher,
    }
}

/// How the visitor of a watch page stands, in a word the page can compare.
fn standing(visitor: &Visitor) -> &'static str {
    match visitor {
        Visitor::Watcher => "",
        Visitor::Waiting { .. } => "waiting",
        Visitor::Refused => "refused",
        Visitor::Expired => "expired",
        Visitor::Removed => "removed",
        Visitor::Person(_) => "person",
    }
}

async fn watch(State(st): St, headers: HeaderMap, Path(token): Path<String>) -> Page {
    let html = watch_page(&st, &headers, &token, "", "").await.map_err(on_watch)?;
    Ok(Html(html).into_response())
}

/// `error` and `name` belong to a request to write that did not work out.
async fn watch_page(
    st: &ApiState,
    headers: &HeaderMap,
    token: &str,
    error: &'static str,
    name: &str,
) -> Result<String, AppError> {
    let ctx = st.app.auth_viewer(token).await?;
    let visitor = st.app.visitor(&ctx, cookie(headers, PERSON_COOKIE)).await?;
    let members = st.app.who(&ctx).await?;
    let rev = st.app.last_rev().await?;
    let msgs = st.app.viewer_tail(&ctx, i64::MAX, PAGE).await?;
    let base = format!("/chat/w/{token}");
    let note = match &visitor {
        Visitor::Refused => t("The chat owner did not allow you to write."),
        Visitor::Expired => t("The chat owner did not answer in 15 minutes. Ask again."),
        Visitor::Removed => t("The chat owner has closed your access. You can still read."),
        _ => "",
    };
    render(&WatchPage {
        events: format!("{base}/events?after={}&rev={rev}", msgs.last().map_or(0, |m| m.id)),
        standing: standing(&visitor),
        chat: ChatView {
            title: ctx.room.name.clone(),
            active: true,
            owner: false,
            delete_on_close: ctx.room.delete_on_close,
            idle: span(ctx.room.idle_minutes),
            invite: None,
            lines: lines_html(&members)?,
            working: working_html(&members)?,
            members: members_html(&members, &base, false, ctx.room.max_seats)?,
            messages: messages_html(&msgs, &members, &base, reader(&visitor))?,
            empty: msgs.is_empty(),
            older: older_than(&msgs),
            group: String::new(),
            asks: String::new(),
            requests: String::new(),
            boss: st.app.owner_of(&ctx).await?,
            asking: Asking {
                code: if let Visitor::Waiting { code } = &visitor { code.clone() } else { String::new() },
                note,
                error,
                name: name.to_string(),
            },
            me: if let Visitor::Person(me) = visitor { me.name } else { String::new() },
            base,
        },
    })
}

async fn watch_older(
    State(st): St,
    headers: HeaderMap,
    Path(token): Path<String>,
    Query(q): Query<BeforeQuery>,
) -> Result<Response, AppError> {
    let ctx = st.app.auth_viewer(&token).await?;
    let visitor = st.app.visitor(&ctx, cookie(&headers, PERSON_COOKIE)).await?;
    let msgs = st.app.viewer_tail(&ctx, q.before, PAGE).await?;
    let members = st.app.who(&ctx).await?;
    let html = messages_html(&msgs, &members, &format!("/chat/w/{token}"), reader(&visitor))?;
    Ok(Json(json!({ "html": html, "older": older_than(&msgs) })).into_response())
}

// ------------------------------------------------------ people who take part

/// The person behind the request, if the owner has let them write.
async fn writer(st: &ApiState, headers: &HeaderMap, token: &str) -> Result<Ctx, AppError> {
    let agent = st.app.auth_viewer(token).await?;
    match st.app.visitor(&agent, cookie(headers, PERSON_COOKIE)).await? {
        Visitor::Person(me) => Ok(me),
        _ => Err(AppError::Forbidden("this page may only read".into())),
    }
}

#[derive(Deserialize)]
struct AskForm {
    #[serde(default)]
    name: String,
}

async fn watch_ask(State(st): St, headers: HeaderMap, Path(token): Path<String>, Form(f): Form<AskForm>) -> Page {
    let agent = st.app.auth_viewer(&token).await.map_err(on_watch)?;
    let back = || Redirect::to(&format!("/chat/w/{token}"));
    // A second click on the button is not a second request.
    let now = st.app.visitor(&agent, cookie(&headers, PERSON_COOKIE)).await.map_err(on_watch)?;
    if matches!(now, Visitor::Person(_) | Visitor::Waiting { .. }) {
        return Ok(back().into_response());
    }
    let name = f.name.clone();
    let (status, error) = match to_end(&st.app, |app| async move { app.ask_to_write(&agent, &name).await }).await {
        Ok(secret) => return Ok(([(SET_COOKIE, person_cookie(&st, &token, &secret))], back()).into_response()),
        Err(e @ AppError::BadRequest(_)) => (e.status(), t("Enter a name: up to 30 letters; digits, spaces, dots and hyphens are fine.")),
        Err(e @ AppError::Conflict(_)) => (e.status(), t("This name is taken in the chat. Choose another one.")),
        Err(e @ AppError::TooMany(_)) => (e.status(), t("Too many requests. Try again in 15 minutes.")),
        Err(e) => return Err(on_watch(e)),
    };
    let html = watch_page(&st, &headers, &token, error, &f.name).await.map_err(on_watch)?;
    Ok((status, Html(html)).into_response())
}

async fn back_to_watch(Path(token): Path<String>) -> Redirect {
    Redirect::to(&format!("/chat/w/{token}"))
}

async fn watch_cancel(State(st): St, headers: HeaderMap, Path(token): Path<String>) -> Page {
    let run = async {
        let agent = st.app.auth_viewer(&token).await?;
        if let Some(secret) = cookie(&headers, PERSON_COOKIE) {
            st.app.withdraw(&agent, secret).await?;
        }
        Ok(Redirect::to(&format!("/chat/w/{token}")).into_response())
    };
    run.await.map_err(on_watch)
}

async fn watch_send(
    State(st): St,
    headers: HeaderMap,
    Path(token): Path<String>,
    Json(msg): Json<NewMsg>,
) -> Result<StatusCode, AppError> {
    let me = writer(&st, &headers, &token).await?;
    st.app.send(&me, &msg).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn watch_upload(
    State(st): St,
    headers: HeaderMap,
    Path(token): Path<String>,
    Query(q): Query<UploadQuery>,
    req: Request,
) -> Result<Json<FileInfo>, AppError> {
    let me = writer(&st, &headers, &token).await?;
    Ok(Json(st.app.agent_add_file(&me, &q.name, &file_body(req).await?).await?))
}

/// A picture of the address, dark on light in any theme.
fn qr_svg(text: &str) -> Result<String, AppError> {
    use std::fmt::Write;
    let qr = qrcodegen::QrCode::encode_text(text, qrcodegen::QrCodeEcc::Medium)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("no QR code for this address: {e}")))?;
    let mut path = String::new();
    for y in 0..qr.size() {
        for x in (0..qr.size()).filter(|x| qr.get_module(*x, y)) {
            let _ = write!(path, "M{x} {y}h1v1h-1z");
        }
    }
    let side = qr.size() + 8;
    Ok(format!("<svg viewBox=\"-4 -4 {side} {side}\" role=\"img\" aria-label=\"{}\"><path d=\"{path}\"/></svg>", t("QR code")))
}

/// Lets a person take their name along to a phone.
async fn phone_code(State(st): St, headers: HeaderMap, Path(token): Path<String>) -> Result<Json<Value>, AppError> {
    let me = writer(&st, &headers, &token).await?;
    let url = format!("{}/chat/p/{}", base_url(&st, &headers), st.app.phone_code(&me, &token));
    Ok(Json(json!({ "svg": qr_svg(&url)?, "seconds": PHONE_SECS })))
}

fn void_phone(err: AppError) -> Page {
    if !matches!(err, AppError::Unauthorized(_)) {
        return Err(on_watch(err));
    }
    let page = NoticePage {
        title: t("The code does not work any more"),
        text: t("It lives for two minutes and works once. Open a new one on the computer: “Members”, “Write from a phone”."),
        home: false,
    };
    Ok((err.status(), Html(render(&page).map_err(on_watch)?)).into_response())
}

/// Only a button: messengers and cameras that peek at the address use nothing up.
async fn phone_page(State(st): St, Path(code): Path<String>) -> Page {
    match st.app.phone_look(&code).await {
        Ok(v) => Ok(Html(render(&PhonePage { name: v.name, room: v.room }).map_err(on_watch)?).into_response()),
        Err(e) => void_phone(e),
    }
}

async fn phone_enter(State(st): St, Path(code): Path<String>) -> Page {
    match to_end(&st.app, |app| async move { app.phone_enter(&code).await }).await {
        Ok((watch, secret)) => {
            let to = Redirect::to(&format!("/chat/w/{watch}"));
            Ok(([(SET_COOKIE, person_cookie(&st, &watch, &secret))], to).into_response())
        }
        Err(e) => void_phone(e),
    }
}

#[derive(Deserialize)]
struct DecideForm {
    request: i64,
    allow: i64,
}

/// The owner answers a request; the list comes back over the stream.
async fn decide(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(f): Form<DecideForm>,
) -> Result<StatusCode, AppError> {
    let (uid, _) = owner(&st, &headers).await?;
    to_end(&st.app, |app| async move { app.decide(uid, &id, f.request, f.allow == 1).await }).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ------------------------------------------------------------- live stream

#[derive(Deserialize)]
struct EventsQuery {
    #[serde(default)]
    room: String,
    #[serde(default)]
    after: i64,
    /// The owner's page already knows of everything up to this message.
    news: Option<i64>,
    /// And of every change of steps up to this one.
    #[serde(default)]
    rev: i64,
}

enum Viewer {
    /// `site` is the address agents are told to come to.
    Owner { session: String, room: String, site: String },
    /// `secret` is the cookie of somebody who writes, or asks to.
    Watch { token: String, secret: Option<String> },
}

/// What changed on the page since the last look.
struct Frame {
    messages: Option<(i64, String)>,
    /// Messages the page has already, whose steps have changed.
    changed: String,
    rev: i64,
    news: Vec<News>,
    /// (part of the page, its current HTML)
    parts: Vec<(&'static str, String)>,
    room: String,
}

impl Viewer {
    /// Access is checked again every time, so a revoked link or a signed-out
    /// session stops receiving messages at once.
    async fn frame(&self, st: &ApiState, after: i64, known: i64, seen: i64) -> Result<Frame, AppError> {
        // Taken first: a change that comes later is for the next look.
        let rev = st.app.last_rev().await?;
        match self {
            Viewer::Owner { session, room, site } => {
                let (uid, _) = st.app.auth_user(session).await?;
                let mut parts = vec![("side", side_html(st, uid, room).await?.0)];
                let mut messages = None;
                let mut changed = String::new();
                if !room.is_empty() {
                    let detail = st.app.room_detail(uid, room).await?;
                    if detail.info.status != "active" {
                        return Err(AppError::Gone("chat is closed".into()));
                    }
                    // Before the messages: what is answered in between comes
                    // with the next look.
                    parts.push(("asks", asks_json(st, room).await?));
                    parts.push(("requests", requests_html(st, room).await?));
                    let msgs = st.app.owner_messages(uid, room, after).await?;
                    let base = format!("/chat/c/{room}");
                    messages = new_messages(&msgs, &detail.members, &base, Reader::Owner)?;
                    changed = changed_html(st, room, seen, after, &detail.members, &base, Reader::Owner).await?;
                    parts.push(("lines", lines_html(&detail.members)?));
                    parts.push(("working", working_html(&detail.members)?));
                    parts.push(("members", members_html(&detail.members, &base, true, detail.info.seats)?));
                    // Plain text; the code changes when somebody is replaced.
                    parts.push(("line", detail.code.map(|c| invite_line(site, &c)).unwrap_or_default()));
                }
                Ok(Frame { messages, changed, rev, news: st.app.news(uid, known).await?, parts, room: room.clone() })
            }
            Viewer::Watch { token, secret } => {
                let ctx: Ctx = st.app.auth_viewer(token).await?;
                let visitor = st.app.visitor(&ctx, secret.as_deref()).await?;
                if let Visitor::Person(me) = &visitor {
                    st.app.person_is_here(me).await?;
                }
                let members = st.app.who(&ctx).await?;
                let asks = asks_json(st, &ctx.room.id).await?;
                let msgs = st.app.viewer_messages(&ctx, after).await?;
                let base = format!("/chat/w/{token}");
                Ok(Frame {
                    messages: new_messages(&msgs, &members, &base, reader(&visitor))?,
                    changed: changed_html(st, &ctx.room.id, seen, after, &members, &base, reader(&visitor)).await?,
                    rev,
                    news: Vec::new(),
                    parts: vec![
                        ("standing", standing(&visitor).to_string()),
                        ("asks", asks),
                        ("lines", lines_html(&members)?),
                        ("working", working_html(&members)?),
                        ("members", members_html(&members, &base, false, ctx.room.max_seats)?),
                    ],
                    room: ctx.room.id,
                })
            }
        }
    }

    /// The owner's chat list follows every room, a watcher only its own.
    fn cares_about(&self, changed: &str, room: &str) -> bool {
        matches!(self, Viewer::Owner { .. }) || changed == room
    }
}

async fn changed_html(
    st: &ApiState,
    room: &str,
    seen: i64,
    upto: i64,
    members: &[Member],
    base: &str,
    reader: Reader<'_>,
) -> Result<String, AppError> {
    let msgs = st.app.changed(room, seen, upto).await?;
    if msgs.is_empty() { Ok(String::new()) } else { messages_html(&msgs, members, base, reader) }
}

fn new_messages(
    msgs: &[Msg],
    members: &[Member],
    base: &str,
    reader: Reader<'_>,
) -> Result<Option<(i64, String)>, AppError> {
    match msgs.last() {
        Some(last) => Ok(Some((last.id, messages_html(msgs, members, base, reader)?))),
        None => Ok(None),
    }
}

/// One plain line per event, ready for a notification.
fn news_lines(mut news: Vec<News>) -> Vec<News> {
    for n in &mut news {
        n.text = if is_notice(&n.kind) { notice(&n.text) } else { plain(&n.text) };
    }
    news
}

fn event(name: &str, html: &str) -> Event {
    // JSON keeps line breaks inside the message intact.
    Event::default().event(name).data(json!({ "html": html }).to_string())
}

fn live(
    st: ApiState,
    viewer: Viewer,
    mut after: i64,
    mut known: i64,
    mut rev: i64,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let stream = async_stream::stream! {
        // A page left open during an update still runs the old script.
        yield Ok(Event::default().event("version").data(asset_version()));
        let mut changes = st.app.subscribe();
        let mut tick = tokio::time::interval(PRESENCE_TICK);
        tick.reset();
        let mut shown: HashMap<&'static str, String> = HashMap::new();
        loop {
            let frame = match viewer.frame(&st, after, known, rev).await {
                Ok(f) => f,
                Err(AppError::Internal(e)) => {
                    tracing::error!("live stream failed: {e:#}");
                    return;
                }
                // Closed, removed or signed out: the page reloads and explains.
                Err(_) => {
                    yield Ok(event("reload", ""));
                    return;
                }
            };
            for (name, html) in frame.parts {
                if shown.get(name) != Some(&html) {
                    yield Ok(event(name, &html));
                    shown.insert(name, html);
                }
            }
            if !frame.changed.is_empty() {
                yield Ok(event("changed", &frame.changed));
            }
            rev = frame.rev;
            // There may be more than one batch waiting.
            let more = frame.messages.is_some() || !frame.news.is_empty();
            if let Some((last, html)) = frame.messages {
                after = last;
                yield Ok(event("messages", &html).id(last.to_string()));
            }
            if let Some(last) = frame.news.last() {
                known = last.id;
                yield Ok(Event::default().event("news").data(json!(news_lines(frame.news)).to_string()));
            }
            if more {
                continue;
            }
            loop {
                tokio::select! {
                    _ = tick.tick() => break,
                    changed = changes.recv() => match changed {
                        Ok(id) if viewer.cares_about(&id, &frame.room) => break,
                        Ok(_) => {}
                        Err(RecvError::Lagged(_)) => break,
                        Err(RecvError::Closed) => return,
                    }
                }
            }
        }
    };
    Sse::new(lang::dressed(stream)).keep_alive(KeepAlive::default())
}

/// After a dropped connection the browser says which message it saw last.
fn resume_from(headers: &HeaderMap, after: i64) -> i64 {
    headers.get("last-event-id").and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok()).unwrap_or(after)
}

async fn owner_events(State(st): St, headers: HeaderMap, Query(q): Query<EventsQuery>) -> Result<impl IntoResponse, AppError> {
    let after = resume_from(&headers, q.after);
    let known = match q.news {
        Some(id) => id,
        None => st.app.news_mark().await?,
    };
    let viewer = Viewer::Owner { session: session(&headers).unwrap_or_default().to_string(), room: q.room, site: base_url(&st, &headers) };
    Ok(live(st, viewer, after, known, q.rev))
}

async fn watch_events(
    State(st): St,
    headers: HeaderMap,
    Path(token): Path<String>,
    Query(q): Query<EventsQuery>,
) -> impl IntoResponse {
    let after = resume_from(&headers, q.after);
    let secret = cookie(&headers, PERSON_COOKIE).map(str::to_string);
    live(st, Viewer::Watch { token, secret }, after, 0, q.rev)
}

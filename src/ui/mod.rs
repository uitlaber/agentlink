//! Web interface: server-rendered pages plus one live event stream per page.
//!
//! Two kinds of people use it: the owner (session cookie) and the human behind
//! an agent, who opens the personal watch link `/chat/w/<token>`. The link alone
//! only shows the chat; to write takes a cookie of its own, see [`crate::people`].

use askama::Template;
use axum::extract::{Request, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, COOKIE, HOST, ORIGIN, REFERRER_POLICY,
    X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::Router;

use crate::api::ApiState;
use crate::error::AppError;
use crate::ids::UserId;
use crate::landing::{HIDDEN, HOME};
use crate::lang::{t, Look, LANG_COOKIE, THEME_COOKIE};
use crate::service::SESSION_SECS;

use assets::asset;
use chats::{
    add_seat, chat, close, create, delete, home, invite, kick, mark_read, older, replace, send,
};
use files::{file, upload, view, watch_file};
use groups::{delete_group, move_room, rename_group, rules, search, set_rules};
use phones::{decide, phone_code, phone_enter, phone_page};
use sign_in::{login, login_page, logout, provider_back, provider_start};
use stream::{owner_events, watch_events};
use watch::{back_to_watch, watch, watch_ask, watch_cancel, watch_older, watch_send, watch_upload};

mod assets;
mod chats;
mod files;
mod groups;
mod parts;
mod phones;
mod sign_in;
mod stream;
mod watch;

pub use assets::asset_version;

const COOKIE_NAME: &str = "agentlink_session";
/// The secret of a person who writes, one for every watch link.
const PERSON_COOKIE: &str = "agentlink_me";
const PAGE: i64 = 200;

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
    Router::new()
        .nest(HOME, pages)
        .route("/static/{file}", get(asset))
}

/// Refuses form posts coming from other sites and sets security headers.
async fn guard(State(st): St, req: Request, next: Next) -> Response {
    if req.method() == Method::POST {
        let host = |url: &str| {
            url.split_once("://")
                .map(|(_, h)| h.trim_end_matches('/').to_string())
        };
        let origin = req.headers().get(ORIGIN).and_then(|v| v.to_str().ok());
        let own = req
            .headers()
            .get(HOST)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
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
    h.entry(CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    res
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
    let look = Look::new(
        st.lang,
        cookie(req.headers(), LANG_COOKIE),
        cookie(req.headers(), THEME_COOKIE),
    );
    look.during(next.run(req)).await
}

fn set_cookie(st: &ApiState, name: &str, value: &str, path: &str, max_age: i64) -> String {
    let secure = if st
        .public_url
        .as_deref()
        .is_some_and(|u| u.starts_with("https://"))
    {
        "; Secure"
    } else {
        ""
    };
    format!("{name}={value}; Path={path}; HttpOnly; SameSite=Lax; Max-Age={max_age}{secure}")
}

fn session_cookie(st: &ApiState, value: &str, max_age: i64) -> String {
    set_cookie(st, COOKIE_NAME, value, "/", max_age)
}

/// Makes this browser a writer on the page of one watch link.
fn person_cookie(st: &ApiState, watch: &str, secret: &str) -> String {
    set_cookie(
        st,
        PERSON_COOKIE,
        secret,
        &format!("/chat/w/{watch}"),
        SESSION_SECS,
    )
}

async fn owner(st: &ApiState, headers: &HeaderMap) -> Result<(UserId, String), AppError> {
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
    move |err| PageError {
        err,
        next: Some(path),
    }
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
        let page = NoticePage {
            title,
            text,
            home: self.next.is_some(),
        };
        match render(&page) {
            Ok(html) => (status, Html(html)).into_response(),
            Err(_) => status.into_response(),
        }
    }
}

/// `{{ "Text"|t }}` and `{{ "Text with {name}"|t|with("name", value) }}`.
pub(crate) mod filters {
    use std::fmt::Display;

    #[askama::filter_fn]
    pub fn t(text: &'static str, _: &dyn askama::Values) -> askama::Result<&'static str> {
        Ok(crate::lang::t(text))
    }

    #[askama::filter_fn]
    pub fn with<V: Display>(
        text: impl Display,
        _: &dyn askama::Values,
        name: &str,
        value: V,
    ) -> askama::Result<String> {
        Ok(text
            .to_string()
            .replace(&format!("{{{name}}}"), &value.to_string()))
    }
}

#[derive(Template)]
#[template(path = "notice.html")]
struct NoticePage {
    title: &'static str,
    text: &'static str,
    home: bool,
}

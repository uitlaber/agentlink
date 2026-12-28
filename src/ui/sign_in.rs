//! Signing in: with Google, GitHub or the admin password.

use askama::Template;
use axum::extract::{Form, Path, Query, State};
use axum::http::header::SET_COOKIE;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use serde::Deserialize;

use crate::api::{base_url, ApiState, ClientAddr};
use crate::error::AppError;
use crate::landing::HOME;
use crate::lang::t;
use crate::oauth;
use crate::service::SESSION_SECS;

use super::{at, cookie, filters, owner, render, session, session_cookie, set_cookie, Page, St};

/// Ties the way back from Google or GitHub to the browser that set out.
const TRIP_COOKIE: &str = "agentlink_trip";
const TRIP_SECS: i64 = 10 * 60;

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

#[derive(Deserialize)]
pub(super) struct NextQuery {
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
    let ok = next
        .strip_prefix("/chat/c/")
        .is_some_and(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric()));
    if ok {
        next.to_string()
    } else {
        HOME.to_string()
    }
}

pub(super) async fn login_page(
    State(st): St,
    headers: HeaderMap,
    Query(q): Query<NextQuery>,
) -> Page {
    let next = safe_next(&q.next);
    if owner(&st, &headers).await.is_ok() {
        return Ok(Redirect::to(&next).into_response());
    }
    let problem = match q.error.as_str() {
        "" => "",
        "email" => t("This account has no confirmed email. Confirm it there and try again."),
        "closed" => {
            t("New accounts can’t be opened right now. People who already have one can sign in.")
        }
        "late" => t("Signing in took more than 10 minutes or began in another tab. Try again."),
        _ => t("Could not sign you in. Try again."),
    };
    let page = LoginPage {
        problem,
        ..LoginPage::new(&st, next)
    };
    Ok(Html(render(&page).map_err(at(HOME))?).into_response())
}

#[derive(Deserialize)]
pub(super) struct LoginForm {
    password: String,
    #[serde(default)]
    next: String,
}

pub(super) async fn login(
    State(st): St,
    ClientAddr(from): ClientAddr,
    Form(f): Form<LoginForm>,
) -> Page {
    let next = safe_next(&f.next);
    match st.app.login_from(&from, &f.password).await {
        Ok(token) => {
            let cookie = session_cookie(&st, &token, SESSION_SECS);
            Ok(([(SET_COOKIE, cookie)], Redirect::to(&next)).into_response())
        }
        Err(e @ (AppError::Unauthorized(_) | AppError::TooMany(_))) => {
            let status = e.status();
            let locked = status == StatusCode::TOO_MANY_REQUESTS;
            let html = render(&LoginPage {
                failed: true,
                locked,
                ..LoginPage::new(&st, next)
            })
            .map_err(at(HOME))?;
            Ok((status, Html(html)).into_response())
        }
        Err(e) => Err(at(HOME)(e)),
    }
}

/// Sends the browser to Google or GitHub.
pub(super) async fn provider_start(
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
    Ok((
        [(
            SET_COOKIE,
            set_cookie(&st, TRIP_COOKIE, &trip, "/chat/login", TRIP_SECS),
        )],
        Redirect::to(&to),
    )
        .into_response())
}

fn way_back(st: &ApiState, headers: &HeaderMap, key: &str) -> String {
    format!("{}/chat/login/{key}/back", base_url(st, headers))
}

#[derive(Deserialize)]
pub(super) struct BackQuery {
    #[serde(default)]
    code: String,
    #[serde(default)]
    state: String,
}

/// The browser is back, with a code when the person has agreed.
pub(super) async fn provider_back(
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
        let next = if next == HOME {
            String::new()
        } else {
            format!("&next={next}")
        };
        (
            [(SET_COOKIE, done.clone())],
            Redirect::to(&format!("/chat/login?error={why}{next}")),
        )
            .into_response()
    };
    let (Some(provider), [from, state, verifier, _]) =
        (st.sign_in.provider(&key), parts.as_slice())
    else {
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
        let person = st
            .sign_in
            .person(provider, &q.code, verifier, &way_back(&st, &headers, &key))
            .await?;
        st.app.login_person(&person, &st.sign_in).await
    };
    match session.await {
        Ok(token) => {
            let mut res = Redirect::to(&next).into_response();
            for c in [done, session_cookie(&st, &token, SESSION_SECS)] {
                res.headers_mut().append(
                    SET_COOKIE,
                    HeaderValue::from_str(&c).expect("cookies are plain ASCII"),
                );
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

pub(super) async fn logout(State(st): St, headers: HeaderMap) -> Page {
    if let Some(token) = session(&headers) {
        st.app.logout(token).await.map_err(at(HOME))?;
    }
    Ok((
        [(SET_COOKIE, session_cookie(&st, "", 0))],
        Redirect::to("/chat/login"),
    )
        .into_response())
}

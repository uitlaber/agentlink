//! Bringing a page to a phone, and letting people in.

use askama::Template;
use axum::extract::{Form, Path, State};
use axum::http::header::SET_COOKIE;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::base_url;
use crate::error::AppError;
use crate::ids::RoomId;
use crate::lang::t;
use crate::people::PHONE_SECS;
use crate::service::to_end;

use super::watch::writer;
use super::{filters, on_watch, owner, person_cookie, render, NoticePage, Page, St};

#[derive(Template)]
#[template(path = "phone.html")]
struct PhonePage {
    name: String,
    room: String,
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
pub(super) async fn phone_code(
    State(st): St,
    headers: HeaderMap,
    Path(token): Path<String>,
) -> Result<Json<Value>, AppError> {
    let me = writer(&st, &headers, &token).await?;
    let url = format!(
        "{}/chat/p/{}",
        base_url(&st, &headers),
        st.app.phone_code(&me, &token)
    );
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
pub(super) async fn phone_page(State(st): St, Path(code): Path<String>) -> Page {
    match st.app.phone_look(&code).await {
        Ok(v) => Ok(Html(
            render(&PhonePage {
                name: v.name,
                room: v.room,
            })
            .map_err(on_watch)?,
        )
        .into_response()),
        Err(e) => void_phone(e),
    }
}

pub(super) async fn phone_enter(State(st): St, Path(code): Path<String>) -> Page {
    match to_end(&st.app, |app| async move { app.phone_enter(&code).await }).await {
        Ok((watch, secret)) => {
            let to = Redirect::to(&format!("/chat/w/{watch}"));
            Ok(([(SET_COOKIE, person_cookie(&st, &watch, &secret))], to).into_response())
        }
        Err(e) => void_phone(e),
    }
}

#[derive(Deserialize)]
pub(super) struct DecideForm {
    request: i64,
    allow: i64,
}

/// The owner answers a request; the list comes back over the stream.
pub(super) async fn decide(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<RoomId>,
    Form(f): Form<DecideForm>,
) -> Result<StatusCode, AppError> {
    let (uid, _) = owner(&st, &headers).await?;
    to_end(&st.app, |app| async move {
        app.decide(uid, &id, f.request, f.allow == 1).await
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

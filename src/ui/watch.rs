//! The page behind the personal link of an agent, where people may take part.

use askama::Template;
use axum::extract::{Form, Path, Query, Request, State};
use axum::http::header::SET_COOKIE;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use crate::api::{file_body, ApiState, UploadQuery};
use crate::error::AppError;
use crate::lang::t;
use crate::people::Visitor;
use crate::service::{to_end, Ctx, FileInfo, NewMsg};

use super::chats::{Asking, BeforeQuery, ChatView};
use super::parts::{
    lines_html, members_html, messages_html, older_than, span, working_html, Reader,
};
use super::{cookie, filters, on_watch, person_cookie, render, Page, St, PAGE, PERSON_COOKIE};

#[derive(Template)]
#[template(path = "watch.html")]
struct WatchPage {
    chat: ChatView,
    events: String,
    /// See [`standing`]; the page loads again when it changes.
    standing: &'static str,
}

pub(super) fn reader(visitor: &Visitor) -> Reader<'_> {
    match visitor {
        Visitor::Person(me) => Reader::Person(&me.name),
        _ => Reader::Watcher,
    }
}

/// How the visitor of a watch page stands, in a word the page can compare.
pub(super) fn standing(visitor: &Visitor) -> &'static str {
    match visitor {
        Visitor::Watcher => "",
        Visitor::Waiting { .. } => "waiting",
        Visitor::Refused => "refused",
        Visitor::Expired => "expired",
        Visitor::Removed => "removed",
        Visitor::Person(_) => "person",
    }
}

pub(super) async fn watch(State(st): St, headers: HeaderMap, Path(token): Path<String>) -> Page {
    let html = watch_page(&st, &headers, &token, "", "")
        .await
        .map_err(on_watch)?;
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
        events: format!(
            "{base}/events?after={}&rev={rev}",
            msgs.last().map_or(0, |m| m.id)
        ),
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
                code: if let Visitor::Waiting { code } = &visitor {
                    code.clone()
                } else {
                    String::new()
                },
                note,
                error,
                name: name.to_string(),
            },
            me: if let Visitor::Person(me) = visitor {
                me.name
            } else {
                String::new()
            },
            base,
        },
    })
}

pub(super) async fn watch_older(
    State(st): St,
    headers: HeaderMap,
    Path(token): Path<String>,
    Query(q): Query<BeforeQuery>,
) -> Result<Response, AppError> {
    let ctx = st.app.auth_viewer(&token).await?;
    let visitor = st
        .app
        .visitor(&ctx, cookie(&headers, PERSON_COOKIE))
        .await?;
    let msgs = st.app.viewer_tail(&ctx, q.before, PAGE).await?;
    let members = st.app.who(&ctx).await?;
    let html = messages_html(
        &msgs,
        &members,
        &format!("/chat/w/{token}"),
        reader(&visitor),
    )?;
    Ok(Json(json!({ "html": html, "older": older_than(&msgs) })).into_response())
}

/// The person behind the request, if the owner has let them write.
pub(super) async fn writer(
    st: &ApiState,
    headers: &HeaderMap,
    token: &str,
) -> Result<Ctx, AppError> {
    let agent = st.app.auth_viewer(token).await?;
    match st
        .app
        .visitor(&agent, cookie(headers, PERSON_COOKIE))
        .await?
    {
        Visitor::Person(me) => Ok(*me),
        _ => Err(AppError::Forbidden("this page may only read".into())),
    }
}

#[derive(Deserialize)]
pub(super) struct AskForm {
    #[serde(default)]
    name: String,
}

pub(super) async fn watch_ask(
    State(st): St,
    headers: HeaderMap,
    Path(token): Path<String>,
    Form(f): Form<AskForm>,
) -> Page {
    let agent = st.app.auth_viewer(&token).await.map_err(on_watch)?;
    let back = || Redirect::to(&format!("/chat/w/{token}"));
    // A second click on the button is not a second request.
    let now = st
        .app
        .visitor(&agent, cookie(&headers, PERSON_COOKIE))
        .await
        .map_err(on_watch)?;
    if matches!(now, Visitor::Person(_) | Visitor::Waiting { .. }) {
        return Ok(back().into_response());
    }
    let name = f.name.clone();
    let (status, error) = match to_end(&st.app, |app| async move {
        app.ask_to_write(&agent, &name).await
    })
    .await
    {
        Ok(secret) => {
            return Ok(
                ([(SET_COOKIE, person_cookie(&st, &token, &secret))], back()).into_response(),
            )
        }
        Err(e @ AppError::BadRequest(_)) => (
            e.status(),
            t("Enter a name: up to 30 letters; digits, spaces, dots and hyphens are fine."),
        ),
        Err(e @ AppError::Conflict(_)) => (
            e.status(),
            t("This name is taken in the chat. Choose another one."),
        ),
        Err(e @ AppError::TooMany(_)) => {
            (e.status(), t("Too many requests. Try again in 15 minutes."))
        }
        Err(e) => return Err(on_watch(e)),
    };
    let html = watch_page(&st, &headers, &token, error, &f.name)
        .await
        .map_err(on_watch)?;
    Ok((status, Html(html)).into_response())
}

pub(super) async fn back_to_watch(Path(token): Path<String>) -> Redirect {
    Redirect::to(&format!("/chat/w/{token}"))
}

pub(super) async fn watch_cancel(
    State(st): St,
    headers: HeaderMap,
    Path(token): Path<String>,
) -> Page {
    let run = async {
        let agent = st.app.auth_viewer(&token).await?;
        if let Some(secret) = cookie(&headers, PERSON_COOKIE) {
            st.app.withdraw(&agent, secret).await?;
        }
        Ok(Redirect::to(&format!("/chat/w/{token}")).into_response())
    };
    run.await.map_err(on_watch)
}

pub(super) async fn watch_send(
    State(st): St,
    headers: HeaderMap,
    Path(token): Path<String>,
    Json(msg): Json<NewMsg>,
) -> Result<StatusCode, AppError> {
    let me = writer(&st, &headers, &token).await?;
    st.app.send(&me, &msg).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn watch_upload(
    State(st): St,
    headers: HeaderMap,
    Path(token): Path<String>,
    Query(q): Query<UploadQuery>,
    req: Request,
) -> Result<Json<FileInfo>, AppError> {
    let me = writer(&st, &headers, &token).await?;
    Ok(Json(
        st.app
            .agent_add_file(&me, &q.name, &file_body(req).await?)
            .await?,
    ))
}

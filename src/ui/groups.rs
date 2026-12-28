//! Groups of chats, rules for agents and search.

use askama::Template;
use axum::extract::{Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Html;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::AppError;
use crate::groups::NewRules;
use crate::ids::RoomId;
use crate::search::Found;
use crate::service::to_end;

use super::chats::place;
use super::{filters, owner, render, St};

#[derive(Template)]
#[template(path = "found.html")]
struct FoundPart {
    f: Found,
    short: bool,
}

#[derive(Deserialize)]
pub(super) struct GroupForm {
    #[serde(default)]
    group: String,
    #[serde(default)]
    name: String,
}

/// These are called by the page script; the list comes back over the stream.
pub(super) async fn move_room(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<RoomId>,
    Form(f): Form<GroupForm>,
) -> Result<StatusCode, AppError> {
    let (uid, _) = owner(&st, &headers).await?;
    let to = place(&f.group, &f.name)?;
    to_end(
        &st.app,
        |app| async move { app.move_room(uid, &id, to).await },
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn rename_group(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<i64>,
    Form(f): Form<GroupForm>,
) -> Result<StatusCode, AppError> {
    let (uid, _) = owner(&st, &headers).await?;
    st.app.rename_group(uid, id, &f.name).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn delete_group(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Result<StatusCode, AppError> {
    let (uid, _) = owner(&st, &headers).await?;
    to_end(
        &st.app,
        |app| async move { app.delete_group(uid, id).await },
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub(super) struct RulesQuery {
    room: Option<RoomId>,
    group: Option<i64>,
}

/// The texts to edit: for all chats and, if asked for, of a chat with its
/// group or of a group alone.
pub(super) async fn rules(
    State(st): St,
    headers: HeaderMap,
    Query(q): Query<RulesQuery>,
) -> Result<Json<Value>, AppError> {
    let (uid, _) = owner(&st, &headers).await?;
    let room = match &q.room {
        Some(id) => Some(st.app.room_rules(uid, id).await?),
        None => None,
    };
    let wanted = q.group.or(room.as_ref().and_then(|r| r.group_id));
    let group = st
        .app
        .groups(uid)
        .await?
        .into_iter()
        .find(|g| Some(g.id) == wanted);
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
pub(super) struct RulesForm {
    all: Option<String>,
    group: Option<Text<i64>>,
    room: Option<Text<RoomId>>,
}

pub(super) async fn set_rules(
    State(st): St,
    headers: HeaderMap,
    Json(f): Json<RulesForm>,
) -> Result<StatusCode, AppError> {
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
pub(super) struct SearchForm {
    q: String,
}

/// By POST, so that what people look for stays out of addresses and logs.
pub(super) async fn search(
    State(st): St,
    headers: HeaderMap,
    Form(f): Form<SearchForm>,
) -> Result<Html<String>, AppError> {
    let (uid, _) = owner(&st, &headers).await?;
    let short = f.q.trim().chars().count() < 2;
    Ok(Html(render(&FoundPart {
        f: st.app.search(uid, &f.q).await?,
        short,
    })?))
}

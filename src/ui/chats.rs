//! Pages of the owner: the list of chats and a chat.

use askama::Template;
use axum::extract::{Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::{base_url, invite_line, ApiState};
use crate::error::AppError;
use crate::groups::Place;
use crate::ids::{MemberId, RoomId, UserId};
use crate::landing::HOME;
use crate::lang::t;
use crate::service::{to_end, NewMsg, NewRoom};

use super::parts::{
    asks_json, lines_html, members_html, messages_html, older_than, requests_html, side_html, span,
    working_html, Reader,
};
use super::{at, filters, owner, render, Page, St, PAGE};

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

/// A watcher asks to write.
#[derive(Default)]
pub(super) struct Asking {
    /// Shown while the request waits; empty otherwise.
    pub(super) code: String,
    /// What has come of the last request.
    pub(super) note: &'static str,
    pub(super) error: &'static str,
    /// What has been typed already.
    pub(super) name: String,
}

/// Everything the conversation column needs, for the owner and for watchers.
pub(super) struct ChatView {
    pub(super) base: String,
    pub(super) title: String,
    pub(super) active: bool,
    pub(super) owner: bool,
    pub(super) delete_on_close: bool,
    /// How long a silence closes the chat; empty for never.
    pub(super) idle: String,
    pub(super) invite: Option<String>,
    pub(super) lines: String,
    pub(super) working: String,
    pub(super) members: String,
    pub(super) messages: String,
    pub(super) empty: bool,
    pub(super) older: Option<i64>,
    /// Name of the group the chat is in; empty for none.
    pub(super) group: String,
    /// See [`asks_json`].
    pub(super) asks: String,
    /// See [`requests_html`].
    pub(super) requests: String,
    /// Name of the person who writes from this page; empty for the owner and
    /// for those who only watch.
    pub(super) me: String,
    /// The owner's name, for people to address them.
    pub(super) boss: String,
    pub(super) asking: Asking,
}

impl ChatView {
    pub(super) fn writes(&self) -> bool {
        self.owner || !self.me.is_empty()
    }
}

#[derive(Deserialize)]
pub(super) struct NewForm {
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
pub(super) fn place(group: &str, name: &str) -> Result<Place, AppError> {
    match group {
        "" | "0" => Ok(Place::Out),
        "new" => Ok(Place::Named(name.to_string())),
        id => id
            .parse()
            .map(Place::Group)
            .map_err(|_| AppError::BadRequest("unknown group".into())),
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

async fn home_page(
    st: &ApiState,
    user: (UserId, String),
    failed: Option<(NewForm, &'static str)>,
) -> Result<String, AppError> {
    let (form, form_error) = failed.unwrap_or_default();
    let mark = st.app.news_mark().await?;
    let (side, has_rooms) = side_html(st, user.0, None).await?;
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

pub(super) async fn home(State(st): St, headers: HeaderMap) -> Page {
    let user = owner(&st, &headers).await.map_err(at(HOME))?;
    Ok(Html(home_page(&st, user, None).await.map_err(at(HOME))?).into_response())
}

pub(super) async fn create(State(st): St, headers: HeaderMap, Form(f): Form<NewForm>) -> Page {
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
            let html = home_page(&st, user, Some((f, why)))
                .await
                .map_err(at(HOME))?;
            Ok((e.status(), Html(html)).into_response())
        }
        Err(e) => Err(at(HOME)(e)),
    }
}

#[derive(Deserialize)]
pub(super) struct ChatQuery {
    /// A message that has to be on the page, however old.
    at: Option<i64>,
}

pub(super) async fn chat(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<RoomId>,
    Query(q): Query<ChatQuery>,
) -> Page {
    chat_page(&st, &headers, &id, q.at)
        .await
        .map_err(at(format!("/chat/c/{id}")))
}

async fn chat_page(
    st: &ApiState,
    headers: &HeaderMap,
    id: &RoomId,
    at: Option<i64>,
) -> Result<Response, AppError> {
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
        Some(g) => st
            .app
            .groups(uid)
            .await?
            .into_iter()
            .find(|x| x.id == g)
            .map(|x| x.name)
            .unwrap_or_default(),
        None => String::new(),
    };
    let (side, has_rooms) = side_html(st, uid, Some(id)).await?;
    let base = format!("/chat/c/{id}");
    let active = room.info.status == "active";
    // A closed chat never changes, so its page only follows the chat list.
    let events = if active {
        format!(
            "/chat/events?room={id}&after={}&news={mark}&rev={rev}",
            msgs.last().map_or(0, |m| m.id)
        )
    } else {
        format!("/chat/events?news={mark}")
    };
    let view = ChatView {
        title: room.info.name.clone(),
        active,
        owner: true,
        delete_on_close: room.info.delete_on_close,
        idle: span(room.info.idle_minutes),
        invite: room
            .code
            .as_deref()
            .map(|c| invite_line(&base_url(st, headers), c)),
        lines: lines_html(&room.members)?,
        working: working_html(&room.members)?,
        members: members_html(&room.members, &base, active, room.info.seats)?,
        messages: messages_html(&msgs, &room.members, &base, Reader::Owner)?,
        empty: msgs.is_empty(),
        older,
        group,
        asks,
        requests: if active {
            requests_html(st, id).await?
        } else {
            String::new()
        },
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
pub(super) struct BeforeQuery {
    pub(super) before: i64,
}

pub(super) async fn older(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<RoomId>,
    Query(q): Query<BeforeQuery>,
) -> Result<Response, AppError> {
    let (uid, _) = owner(&st, &headers).await?;
    let msgs = st.app.owner_tail(uid, &id, q.before, PAGE).await?;
    let members = st.app.room_detail(uid, &id).await?.members;
    Ok(Json(json!({ "html": messages_html(&msgs, &members, &format!("/chat/c/{id}"), Reader::Owner)?, "older": older_than(&msgs) })).into_response())
}

/// Called by the page script; the message itself comes back over the stream.
pub(super) async fn send(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<RoomId>,
    Json(msg): Json<NewMsg>,
) -> Result<StatusCode, AppError> {
    let (uid, name) = owner(&st, &headers).await?;
    st.app.owner_send(uid, &name, &id, &msg).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub(super) struct ReadMark {
    /// Nothing means "all of it".
    last: Option<i64>,
}

/// The page tells what its reader has seen, so unread counts agree on every
/// device.
pub(super) async fn mark_read(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<RoomId>,
    Json(mark): Json<ReadMark>,
) -> Result<StatusCode, AppError> {
    let (uid, _) = owner(&st, &headers).await?;
    st.app.owner_read(uid, &id, mark.last).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn add_seat(State(st): St, headers: HeaderMap, Path(id): Path<RoomId>) -> Page {
    let run = async {
        let (uid, _) = owner(&st, &headers).await?;
        let seats = st.app.room_detail(uid, &id).await?.info.seats;
        st.app.set_seats(uid, &id, seats + 1).await
    };
    run.await.map_err(at(format!("/chat/c/{id}")))?;
    Ok(Redirect::to(&format!("/chat/c/{id}#manage")).into_response())
}

#[derive(Deserialize)]
pub(super) struct KickForm {
    participant: MemberId,
}

pub(super) async fn kick(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<RoomId>,
    Form(f): Form<KickForm>,
) -> Page {
    let room = id.clone();
    let run = async {
        let (uid, _) = owner(&st, &headers).await?;
        to_end(&st.app, |app| async move {
            app.kick(uid, &room, f.participant).await
        })
        .await
    };
    run.await.map_err(at(format!("/chat/c/{id}")))?;
    Ok(Redirect::to(&format!("/chat/c/{id}#manage")).into_response())
}

/// What to send to the next programmer; the page puts it on the clipboard.
pub(super) async fn replace(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<RoomId>,
    Form(f): Form<KickForm>,
) -> Result<Json<Value>, AppError> {
    let (uid, _) = owner(&st, &headers).await?;
    let code = to_end(&st.app, |app| async move {
        app.replace(uid, &id, f.participant).await
    })
    .await?;
    Ok(Json(
        json!({ "line": invite_line(&base_url(&st, &headers), &code) }),
    ))
}

pub(super) async fn invite(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<RoomId>,
) -> Result<Json<Value>, AppError> {
    let (uid, _) = owner(&st, &headers).await?;
    let code = st.app.room_detail(uid, &id).await?.code;
    let line = code.map(|c| invite_line(&base_url(&st, &headers), &c));
    Ok(Json(json!({ "line": line })))
}

pub(super) async fn close(State(st): St, headers: HeaderMap, Path(id): Path<RoomId>) -> Page {
    let room = id.clone();
    let run = async {
        let (uid, name) = owner(&st, &headers).await?;
        let gone = st.app.room_detail(uid, &id).await?.info.delete_on_close;
        to_end(&st.app, |app| async move {
            app.owner_close(uid, &name, &room).await
        })
        .await?;
        Ok(gone)
    };
    let gone = run.await.map_err(at(format!("/chat/c/{id}")))?;
    Ok(Redirect::to(&if gone {
        HOME.to_string()
    } else {
        format!("/chat/c/{id}")
    })
    .into_response())
}

pub(super) async fn delete(State(st): St, headers: HeaderMap, Path(id): Path<RoomId>) -> Page {
    let room = id.clone();
    let run = async {
        let (uid, _) = owner(&st, &headers).await?;
        to_end(
            &st.app,
            |app| async move { app.delete_room(uid, &room).await },
        )
        .await
    };
    run.await.map_err(at(format!("/chat/c/{id}")))?;
    Ok(Redirect::to(HOME).into_response())
}

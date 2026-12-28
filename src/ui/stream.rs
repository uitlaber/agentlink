//! The live stream that keeps an open page up to date.

use std::collections::HashMap;
use std::convert::Infallible;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::IntoResponse;
use futures_core::Stream;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;

use crate::api::{base_url, invite_line, ApiState};
use crate::error::AppError;
use crate::ids::RoomId;
use crate::lang;
use crate::people::Visitor;
use crate::service::{is_notice, Ctx, Member, Msg, News};

use super::assets::asset_version;
use super::parts::{
    asks_json, lines_html, members_html, messages_html, notice, plain, requests_html, side_html,
    working_html, Reader,
};
use super::watch::{reader, standing};
use super::{cookie, session, St, PERSON_COOKIE};

/// How often a live page re-checks who is online.
const PRESENCE_TICK: Duration = Duration::from_secs(20);

#[derive(Deserialize)]
pub(super) struct EventsQuery {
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
    Owner {
        session: String,
        /// The chat that is open, if any.
        room: Option<RoomId>,
        site: String,
    },
    /// `secret` is the cookie of somebody who writes, or asks to.
    Watch {
        token: String,
        secret: Option<String>,
    },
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
    room: Option<RoomId>,
}

impl Viewer {
    /// Access is checked again every time, so a revoked link or a signed-out
    /// session stops receiving messages at once.
    async fn frame(
        &self,
        st: &ApiState,
        after: i64,
        known: i64,
        seen: i64,
    ) -> Result<Frame, AppError> {
        // Taken first: a change that comes later is for the next look.
        let rev = st.app.last_rev().await?;
        match self {
            Viewer::Owner {
                session,
                room,
                site,
            } => {
                let (uid, _) = st.app.auth_user(session).await?;
                let mut parts = vec![("side", side_html(st, uid, room.as_ref()).await?.0)];
                let mut messages = None;
                let mut changed = String::new();
                if let Some(room) = room {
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
                    changed =
                        changed_html(st, room, seen, after, &detail.members, &base, Reader::Owner)
                            .await?;
                    parts.push(("lines", lines_html(&detail.members)?));
                    parts.push(("working", working_html(&detail.members)?));
                    parts.push((
                        "members",
                        members_html(&detail.members, &base, true, detail.info.seats)?,
                    ));
                    // Plain text; the code changes when somebody is replaced.
                    parts.push((
                        "line",
                        detail
                            .code
                            .map(|c| invite_line(site, &c))
                            .unwrap_or_default(),
                    ));
                }
                Ok(Frame {
                    messages,
                    changed,
                    rev,
                    news: st.app.news(uid, known).await?,
                    parts,
                    room: room.clone(),
                })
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
                    changed: changed_html(
                        st,
                        &ctx.room.id,
                        seen,
                        after,
                        &members,
                        &base,
                        reader(&visitor),
                    )
                    .await?,
                    rev,
                    news: Vec::new(),
                    parts: vec![
                        ("standing", standing(&visitor).to_string()),
                        ("asks", asks),
                        ("lines", lines_html(&members)?),
                        ("working", working_html(&members)?),
                        (
                            "members",
                            members_html(&members, &base, false, ctx.room.max_seats)?,
                        ),
                    ],
                    room: Some(ctx.room.id),
                })
            }
        }
    }

    /// The owner's chat list follows every room, a watcher only its own.
    fn cares_about(&self, changed: &Option<RoomId>, room: &Option<RoomId>) -> bool {
        matches!(self, Viewer::Owner { .. }) || changed == room
    }
}

async fn changed_html(
    st: &ApiState,
    room: &RoomId,
    seen: i64,
    upto: i64,
    members: &[Member],
    base: &str,
    reader: Reader<'_>,
) -> Result<String, AppError> {
    let msgs = st.app.changed(room, seen, upto).await?;
    if msgs.is_empty() {
        Ok(String::new())
    } else {
        messages_html(&msgs, members, base, reader)
    }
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
        n.text = if is_notice(&n.kind) {
            notice(&n.text)
        } else {
            plain(&n.text)
        };
    }
    news
}

fn event(name: &str, html: &str) -> Event {
    // JSON keeps line breaks inside the message intact.
    Event::default()
        .event(name)
        .data(json!({ "html": html }).to_string())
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
    headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .unwrap_or(after)
}

pub(super) async fn owner_events(
    State(st): St,
    headers: HeaderMap,
    Query(q): Query<EventsQuery>,
) -> Result<impl IntoResponse, AppError> {
    let after = resume_from(&headers, q.after);
    let known = match q.news {
        Some(id) => id,
        None => st.app.news_mark().await?,
    };
    let viewer = Viewer::Owner {
        session: session(&headers).unwrap_or_default().to_string(),
        room: (!q.room.is_empty()).then(|| q.room.into()),
        site: base_url(&st, &headers),
    };
    Ok(live(st, viewer, after, known, q.rev))
}

pub(super) async fn watch_events(
    State(st): St,
    headers: HeaderMap,
    Path(token): Path<String>,
    Query(q): Query<EventsQuery>,
) -> impl IntoResponse {
    let after = resume_from(&headers, q.after);
    let secret = cookie(&headers, PERSON_COOKIE).map(str::to_string);
    live(st, Viewer::Watch { token, secret }, after, 0, q.rev)
}

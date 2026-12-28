//! Reading: history, news and waiting for new messages.

use std::collections::HashMap;
use std::time::Duration;

use serde::Serialize;
use tokio::sync::broadcast;
use tokio::time::Instant;

use crate::ask::{Answer, Question};
use crate::crypto;
use crate::error::{AppError, Result};
use crate::ids::{MemberId, RoomId, UserId};
use crate::steps::{Progress, Step};

use super::files::FileInfo;
use super::members::Ctx;
use super::rooms::Room;
use super::{now, App};

pub const MAX_WAIT_SECS: u64 = 60;
const READ_BATCH: i64 = 100;
/// How much of the original message a reply carries along.
const QUOTE_CHARS: usize = 200;

#[derive(Serialize, Debug)]
pub struct Msg {
    pub id: i64,
    /// Sender name, or "system" for service notices.
    pub from: String,
    /// "agent", "human", "owner" or "system".
    pub kind: String,
    /// The agent a human came with.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub with: Option<String>,
    pub text: String,
    /// Unix time, seconds.
    pub at: i64,
    /// Names of the people the message is for; empty means everyone.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub to: Vec<String>,
    /// Whether the reading agent is among them. Absent when it is for everyone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub for_you: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<Quote>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<FileInfo>,
    /// Questions to the owner, see [`crate::ask`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ask: Vec<Question>,
    /// The message that answers them; absent while they wait.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answered_by: Option<i64>,
    /// Answers to the questions in `reply_to`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<Answer>,
    /// The questions can still be answered.
    #[serde(skip)]
    pub open: bool,
    /// Progress of a job, see [`crate::steps`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<Step>,
    /// When the steps changed last.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
    /// The chat is not closed.
    #[serde(skip)]
    pub live: bool,
}

/// Questions nobody has answered yet.
#[derive(Serialize, Debug)]
pub struct Waiting {
    pub id: i64,
    pub name: String,
    /// Whoever asked is still in the chat.
    #[serde(skip)]
    pub here: bool,
}

/// The beginning of the message a reply answers.
#[derive(Serialize, Debug, Clone)]
pub struct Quote {
    pub id: i64,
    pub from: String,
    pub text: String,
}

/// Something that happened in one of the owner's chats, for notifications.
#[derive(Serialize, Debug)]
pub struct News {
    pub id: i64,
    pub room: RoomId,
    pub room_name: String,
    pub from: String,
    /// "agent", "human", "system", "presence" or "request".
    pub kind: String,
    /// The beginning of the message.
    pub text: String,
    /// The owner was addressed by name.
    pub to_me: bool,
}

#[derive(sqlx::FromRow)]
struct RawNews {
    id: i64,
    room_id: RoomId,
    sender: String,
    kind: String,
    body_ct: Vec<u8>,
    to_ids: Option<String>,
}

#[derive(sqlx::FromRow)]
struct RawMsg {
    id: i64,
    participant_id: Option<MemberId>,
    sender: String,
    kind: String,
    body_ct: Vec<u8>,
    created_at: i64,
    to_ids: Option<String>,
    reply_to: Option<i64>,
    form_ct: Option<Vec<u8>>,
    answered_by: Option<i64>,
    rev: Option<i64>,
}

const MSG_COLS: &str = "id, participant_id, sender, kind, body_ct, created_at, to_ids, reply_to, form_ct, answered_by, rev";

fn excerpt(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(QUOTE_CHARS) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line,
    }
}

/// Written by the service itself.
pub fn is_notice(kind: &str) -> bool {
    matches!(kind, "system" | "presence" | "request")
}

/// Kinds of messages nobody but the owner sees. "request" is there to ring at
/// the owner and is not a part of the conversation at all.
pub(super) const PRIVATE: &str = "('presence', 'request')";

impl App {
    pub async fn waiting(&self, room_id: &RoomId) -> Result<Vec<Waiting>> {
        let rows: Vec<(i64, String, bool)> = sqlx::query_as(
            "SELECT m.id, m.sender, p.left_at IS NULL FROM messages m JOIN participants p ON p.id = m.participant_id \
             WHERE m.room_id = ? AND m.answered_by = 0 ORDER BY m.id",
        )
        .bind(room_id)
        .fetch_all(&self.db)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, name, here)| Waiting { id, name, here })
            .collect())
    }

    /// `rows` are in order of id. `me` is the participant they are read by.
    async fn decode_msgs(
        &self,
        room: &Room,
        rows: Vec<RawMsg>,
        me: Option<MemberId>,
    ) -> Result<Vec<Msg>> {
        let (Some(first), Some(last)) = (rows.first().map(|r| r.id), rows.last().map(|r| r.id))
        else {
            return Ok(Vec::new());
        };
        let text = |ct: &[u8]| crypto::open_string(&room.key, room.id.as_bytes(), ct);
        let from = |kind: &str, sender: String| {
            if is_notice(kind) {
                "system".to_string()
            } else {
                sender
            }
        };

        let mut names: HashMap<MemberId, String> = HashMap::new();
        let mut with: HashMap<MemberId, String> = HashMap::new();
        if rows.iter().any(|r| r.kind == "human") {
            with = self
                .members(&room.id)
                .await?
                .into_iter()
                .filter_map(|m| Some((m.id, m.with?)))
                .collect();
        }
        if rows.iter().any(|r| r.to_ids.is_some()) {
            names = self
                .members(&room.id)
                .await?
                .into_iter()
                .map(|m| (m.id, m.name))
                .collect();
            names.insert(MemberId::OWNER, self.owner_name(room).await?);
        }

        let mut quotes: HashMap<i64, Quote> = HashMap::new();
        if rows.iter().any(|r| r.reply_to.is_some()) {
            let originals: Vec<RawMsg> = sqlx::query_as(&format!(
                "SELECT {MSG_COLS} FROM messages WHERE room_id = ?1 AND id IN \
                 (SELECT reply_to FROM messages WHERE room_id = ?1 AND id BETWEEN ?2 AND ?3)"
            ))
            .bind(&room.id)
            .bind(first)
            .bind(last)
            .fetch_all(&self.db)
            .await?;
            for o in originals {
                quotes.insert(
                    o.id,
                    Quote {
                        id: o.id,
                        from: from(&o.kind, o.sender),
                        text: excerpt(&text(&o.body_ct)?),
                    },
                );
            }
        }

        let mut files: HashMap<i64, Vec<FileInfo>> = HashMap::new();
        let found: Vec<(i64, String, Vec<u8>, String, i64)> = sqlx::query_as(
            "SELECT message_id, id, name_ct, mime, size FROM files \
             WHERE room_id = ? AND message_id BETWEEN ? AND ? ORDER BY rowid",
        )
        .bind(&room.id)
        .bind(first)
        .bind(last)
        .fetch_all(&self.db)
        .await?;
        for (message, id, name_ct, mime, size) in found {
            let name = crypto::open_string(
                &room.key,
                &[room.id.as_bytes(), id.as_bytes()].concat(),
                &name_ct,
            )?;
            files.entry(message).or_default().push(FileInfo {
                id,
                name,
                size,
                mime,
            });
        }

        rows.into_iter()
            .map(|r| {
                let (mut ask, mut answers, mut progress) =
                    (Vec::new(), Vec::new(), Progress::default());
                match &r.form_ct {
                    Some(ct) if r.answered_by.is_some() => ask = room.open_form(ct)?,
                    Some(ct) if r.rev.is_some() => progress = room.open_form(ct)?,
                    Some(ct) => answers = room.open_form(ct)?,
                    None => {}
                }
                let to: Vec<MemberId> = r
                    .to_ids
                    .iter()
                    .flat_map(|ids| ids.split(','))
                    .filter_map(|id| id.parse().ok())
                    .collect();
                Ok(Msg {
                    id: r.id,
                    from: from(&r.kind, r.sender),
                    with: r
                        .participant_id
                        .filter(|_| r.kind == "human")
                        .and_then(|id| with.get(&id).cloned()),
                    kind: r.kind,
                    text: text(&r.body_ct)?,
                    at: r.created_at,
                    for_you: me.filter(|_| !to.is_empty()).map(|me| to.contains(&me)),
                    to: to.iter().filter_map(|id| names.get(id).cloned()).collect(),
                    reply_to: r.reply_to.and_then(|id| quotes.get(&id).cloned()),
                    files: files.remove(&r.id).unwrap_or_default(),
                    ask,
                    answers,
                    answered_by: r.answered_by.filter(|id| *id != 0),
                    open: r.answered_by == Some(0) && room.status == "active",
                    updated_at: r.rev.map(|_| progress.updated),
                    steps: progress.steps,
                    live: room.status == "active",
                })
            })
            .collect()
    }

    /// The newest change of steps in all chats.
    pub async fn last_rev(&self) -> Result<i64> {
        let (rev,): (i64,) =
            sqlx::query_as("SELECT COALESCE(MAX(rev), 0) FROM messages WHERE rev IS NOT NULL")
                .fetch_one(&self.db)
                .await?;
        Ok(rev)
    }

    /// Messages up to id `upto` whose steps changed after `rev`. The caller
    /// has made sure that the room may be read.
    pub async fn changed(&self, room_id: &RoomId, rev: i64, upto: i64) -> Result<Vec<Msg>> {
        let rows: Vec<RawMsg> = sqlx::query_as(&format!(
            "SELECT {MSG_COLS} FROM messages WHERE room_id = ? AND rev > ? AND id <= ? ORDER BY id"
        ))
        .bind(room_id)
        .bind(rev)
        .bind(upto)
        .fetch_all(&self.db)
        .await?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let room = self
            .load_room(room_id)
            .await?
            .ok_or_else(|| AppError::Gone("chat no longer exists".into()))?;
        self.decode_msgs(&room, rows, None).await
    }

    /// Messages with id greater than `after`, oldest first. Who came and went
    /// silent (`presence`) is told to the owner only.
    async fn messages_after(
        &self,
        room: &Room,
        after: i64,
        limit: i64,
        owner: bool,
    ) -> Result<Vec<Msg>> {
        let hide = if owner { "('request')" } else { PRIVATE };
        let rows = sqlx::query_as(
            &format!("SELECT {MSG_COLS} FROM messages WHERE room_id = ? AND id > ? AND kind NOT IN {hide} ORDER BY id LIMIT ?"),
        )
        .bind(&room.id)
        .bind(after)
        .bind(limit)
        .fetch_all(&self.db)
        .await?;
        self.decode_msgs(room, rows, None).await
    }

    /// The last `limit` messages with id below `before`, oldest first.
    async fn messages_tail(
        &self,
        room: &Room,
        before: i64,
        limit: i64,
        me: Option<MemberId>,
        owner: bool,
    ) -> Result<Vec<Msg>> {
        let hide = if owner { "('request')" } else { PRIVATE };
        let mut rows: Vec<RawMsg> = sqlx::query_as(
            &format!("SELECT {MSG_COLS} FROM messages WHERE room_id = ? AND id < ? AND kind NOT IN {hide} ORDER BY id DESC LIMIT ?"),
        )
        .bind(&room.id)
        .bind(before)
        .bind(limit)
        .fetch_all(&self.db)
        .await?;
        rows.reverse();
        self.decode_msgs(room, rows, me).await
    }

    pub async fn owner_messages(
        &self,
        owner_id: UserId,
        id: &RoomId,
        after: i64,
    ) -> Result<Vec<Msg>> {
        let room = self.owned_room(owner_id, id).await?;
        self.messages_after(&room, after, 500, true).await
    }

    pub async fn owner_tail(
        &self,
        owner_id: UserId,
        id: &RoomId,
        before: i64,
        limit: i64,
    ) -> Result<Vec<Msg>> {
        let room = self.owned_room(owner_id, id).await?;
        self.messages_tail(&room, before, limit, None, true).await
    }

    /// Everything from a little before message `at` up to now, and whether
    /// there is more before that.
    pub async fn owner_around(
        &self,
        owner_id: UserId,
        id: &RoomId,
        at: i64,
    ) -> Result<(Vec<Msg>, bool)> {
        const BEFORE: i64 = 30;
        let room = self.owned_room(owner_id, id).await?;
        let mut msgs = self.messages_tail(&room, at, BEFORE, None, true).await?;
        let more = msgs.len() as i64 == BEFORE;
        // What does not fit arrives over the live stream.
        msgs.extend(self.messages_after(&room, at - 1, 5000, true).await?);
        Ok((msgs, more))
    }

    /// The owner has seen the chat up to this message.
    /// Without `last` everything there is counts as read.
    pub async fn owner_read(&self, owner_id: UserId, id: &RoomId, last: Option<i64>) -> Result<()> {
        let res = sqlx::query(
            "UPDATE rooms SET owner_read_id = m.id \
             FROM (SELECT MAX(id) AS id FROM messages WHERE room_id = ?2 AND (?1 IS NULL OR id = ?1)) AS m \
             WHERE rooms.id = ?2 AND owner_id = ?3 AND owner_read_id < m.id",
        )
        .bind(last)
        .bind(id)
        .bind(owner_id)
        .execute(&self.db)
        .await?;
        if res.rows_affected() > 0 {
            self.notify(id);
        }
        Ok(())
    }

    /// Where the news stand now: everything later is news.
    pub async fn news_mark(&self) -> Result<i64> {
        let (id,): (i64,) = sqlx::query_as("SELECT COALESCE(MAX(id), 0) FROM messages")
            .fetch_one(&self.db)
            .await?;
        Ok(id)
    }

    /// What agents and people wrote in all chats of the owner after message `after`.
    pub async fn news(&self, owner_id: UserId, after: i64) -> Result<Vec<News>> {
        let rows: Vec<RawNews> = sqlx::query_as(
            "SELECT m.id, m.room_id, m.sender, m.kind, m.body_ct, m.to_ids FROM messages m \
             JOIN rooms r ON r.id = m.room_id \
             WHERE r.owner_id = ? AND m.id > ? AND m.kind != 'owner' ORDER BY m.id LIMIT 50",
        )
        .bind(owner_id)
        .bind(after)
        .fetch_all(&self.db)
        .await?;
        let mut rooms: HashMap<RoomId, Room> = HashMap::new();
        let mut out = Vec::with_capacity(rows.len());
        for RawNews {
            id,
            room_id,
            sender,
            kind,
            body_ct,
            to_ids,
        } in rows
        {
            if !rooms.contains_key(&room_id) {
                // Deleted a moment ago: nothing to tell any more.
                let Some(room) = self.load_room(&room_id).await? else {
                    continue;
                };
                rooms.insert(room_id.clone(), room);
            }
            let room = &rooms[&room_id];
            out.push(News {
                id,
                room_name: room.name.clone(),
                from: sender,
                kind,
                text: excerpt(&crypto::open_string(
                    &room.key,
                    room_id.as_bytes(),
                    &body_ct,
                )?),
                to_me: to_ids.is_some_and(|ids| ids.contains(&format!(",{},", MemberId::OWNER))),
                room: room_id,
            });
        }
        Ok(out)
    }

    pub async fn viewer_messages(&self, ctx: &Ctx, after: i64) -> Result<Vec<Msg>> {
        self.messages_after(&ctx.room, after, 500, false).await
    }

    pub async fn viewer_tail(&self, ctx: &Ctx, before: i64, limit: i64) -> Result<Vec<Msg>> {
        self.messages_tail(&ctx.room, before, limit, None, false)
            .await
    }

    /// Is there anything unread that this participant should wake up for?
    /// A message for somebody else can wait until there is, and so can the
    /// progress of a job, which is there for people to look at.
    async fn has_news(&self, ctx: &Ctx) -> Result<bool> {
        let (n,): (i64,) = sqlx::query_as(&format!(
            "SELECT EXISTS (SELECT 1 FROM messages m \
             WHERE m.room_id = ?1 AND m.kind NOT IN {PRIVATE} \
               AND m.id > (SELECT last_read_id FROM participants WHERE id = ?2) \
               AND (m.participant_id IS NULL OR m.participant_id != ?2) \
               AND ((m.to_ids IS NULL AND m.rev IS NULL) OR instr(m.to_ids, ',' || ?2 || ',') > 0))"
        ))
        .bind(&ctx.room.id)
        .bind(ctx.pid)
        .fetch_one(&self.db)
        .await?;
        Ok(n != 0)
    }

    async fn unread(&self, ctx: &Ctx) -> Result<Vec<Msg>> {
        let rows: Vec<RawMsg> = sqlx::query_as(&format!(
            "SELECT {MSG_COLS} FROM messages \
             WHERE room_id = ? AND kind NOT IN {PRIVATE} \
               AND id > (SELECT last_read_id FROM participants WHERE id = ?) \
               AND (participant_id IS NULL OR participant_id != ?) \
             ORDER BY id LIMIT ?",
        ))
        .bind(&ctx.room.id)
        .bind(ctx.pid)
        .bind(ctx.pid)
        .bind(READ_BATCH)
        .fetch_all(&self.db)
        .await?;
        let msgs = self.decode_msgs(&ctx.room, rows, Some(ctx.pid)).await?;
        if let Some(last) = msgs.last() {
            sqlx::query("UPDATE participants SET last_read_id = ? WHERE id = ?")
                .bind(last.id)
                .bind(ctx.pid)
                .execute(&self.db)
                .await?;
        }
        // Notices and what is said to others give an agent nothing to do.
        if msgs
            .iter()
            .any(|m| m.for_you != Some(false) && !is_notice(&m.kind))
        {
            sqlx::query("UPDATE participants SET taken_at = ? WHERE id = ?")
                .bind(now())
                .bind(ctx.pid)
                .execute(&self.db)
                .await?;
            self.notify(&ctx.room.id);
        } else if msgs.is_empty() {
            self.back_for_more(ctx).await?;
        }
        Ok(msgs)
    }

    /// The agent has nothing left to read and is not busy any more.
    async fn back_for_more(&self, ctx: &Ctx) -> Result<()> {
        let res = sqlx::query(
            "UPDATE participants SET taken_at = NULL WHERE id = ? AND taken_at IS NOT NULL",
        )
        .bind(ctx.pid)
        .execute(&self.db)
        .await?;
        if res.rows_affected() > 0 {
            self.notify(&ctx.room.id);
        }
        Ok(())
    }

    /// Returns messages from others that this participant has not seen yet and
    /// marks them read. With `wait_secs > 0` it blocks until a message arrives
    /// or the time runs out, in which case the list is empty. Messages for
    /// others do not end the wait; they come along with the next one that does.
    pub async fn read(&self, ctx: &Ctx, wait_secs: u64) -> Result<Vec<Msg>> {
        // Subscribe before the first check so a message arriving in between is not missed.
        let mut rx = self.subscribe();
        let deadline = Instant::now() + Duration::from_secs(wait_secs.min(MAX_WAIT_SECS));
        loop {
            if wait_secs == 0 || self.has_news(ctx).await? {
                return self.unread(ctx).await;
            }
            self.back_for_more(ctx).await?;
            'wait: loop {
                match tokio::time::timeout_at(deadline, rx.recv()).await {
                    Err(_) | Ok(Err(broadcast::error::RecvError::Closed)) => return Ok(Vec::new()),
                    Ok(Ok(Some(room_id))) if room_id == ctx.room.id => break 'wait,
                    Ok(Ok(_)) => continue,
                    // Missed some notifications: re-check to be safe.
                    Ok(Err(broadcast::error::RecvError::Lagged(_))) => break 'wait,
                }
            }
            // Something changed. If our access ended meanwhile, say so instead
            // of waiting on a chat that will never answer.
            let alive: Option<(String, Option<i64>)> = sqlx::query_as(
                "SELECT r.status, p.left_at FROM participants p JOIN rooms r ON r.id = p.room_id WHERE p.id = ?",
            )
            .bind(ctx.pid)
            .fetch_optional(&self.db)
            .await?;
            match alive {
                None => return Err(AppError::Gone("chat was closed and deleted".into())),
                Some((_, Some(_))) => {
                    return Err(AppError::Forbidden(
                        "you no longer have access to this chat".into(),
                    ))
                }
                Some((status, None)) if status != "active" => {
                    // Deliver the closing notice, then the next call gets 410.
                    return self.unread(ctx).await;
                }
                Some(_) => {}
            }
        }
    }

    pub async fn history(&self, ctx: &Ctx, before: i64, limit: i64) -> Result<Vec<Msg>> {
        self.messages_tail(&ctx.room, before, limit.clamp(1, 500), Some(ctx.pid), false)
            .await
    }
}

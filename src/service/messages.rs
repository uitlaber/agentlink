//! Writing: messages, questions, answers and steps.

use serde::Deserialize;

use crate::ask::{self, Answer, Pick, Question};
use crate::crypto;
use crate::error::{AppError, Result};
use crate::ids::{MemberId, RoomId, UserId};
use crate::steps::{self, NewStep, Progress};

use super::files::MAX_FILES;
use super::members::Ctx;
use super::reading::PRIVATE;
use super::rooms::Room;
use super::{now, same_name, App};

pub const MAX_TEXT_BYTES: usize = 32 * 1024;
/// A message to send.
#[derive(Deserialize, Debug, Default)]
pub struct NewMsg {
    #[serde(default)]
    pub text: String,
    /// Who should answer. `None`: the author of `reply_to`, or everyone.
    /// An empty list always means everyone.
    #[serde(default)]
    pub to: Option<Vec<String>>,
    #[serde(default)]
    pub reply_to: Option<i64>,
    /// Ids of uploaded files.
    #[serde(default)]
    pub files: Vec<String>,
    /// Questions for the owner to answer with a click; from agents only.
    #[serde(default)]
    pub ask: Vec<Question>,
    /// Answers to the questions in `reply_to`; from the owner only.
    #[serde(default)]
    pub answers: Option<Vec<Pick>>,
    /// Steps of a job, to be updated later; from agents only.
    #[serde(default)]
    pub steps: Vec<NewStep>,
}

/// What a message carries besides its text.
#[derive(Default)]
pub(super) struct Extra {
    to_ids: Option<String>,
    form: Form,
}

#[derive(Default)]
enum Form {
    #[default]
    None,
    Ask(Vec<Question>),
    Answers(Vec<Answer>),
    Steps(Progress),
}

impl Form {
    fn json(&self) -> Option<Vec<u8>> {
        match self {
            Form::None => None,
            Form::Ask(q) => serde_json::to_vec(q).ok(),
            Form::Answers(a) => serde_json::to_vec(a).ok(),
            Form::Steps(p) => serde_json::to_vec(p).ok(),
        }
    }
}

pub(super) fn form_aad(room_id: &RoomId) -> Vec<u8> {
    [room_id.as_bytes(), b"form"].concat()
}

fn clean_text(raw: &str, may_be_empty: bool) -> Result<&str> {
    if raw.trim().is_empty() && !may_be_empty {
        return Err(AppError::BadRequest("text must not be empty".into()));
    }
    if raw.len() > MAX_TEXT_BYTES {
        return Err(AppError::BadRequest(format!(
            "text is larger than {MAX_TEXT_BYTES} bytes"
        )));
    }
    Ok(raw)
}

impl App {
    /// A service notice, for everyone.
    pub(crate) async fn notice(
        &self,
        room: &Room,
        participant_id: Option<MemberId>,
        text: &str,
    ) -> Result<i64> {
        self.insert(
            room,
            participant_id,
            "",
            "system",
            &NewMsg {
                text: text.into(),
                ..NewMsg::default()
            },
            Extra::default(),
        )
        .await
    }

    /// Rings at the owner about somebody on the page of this agent.
    pub(crate) async fn tell_owner(&self, room: &Room, agent: MemberId, text: &str) -> Result<i64> {
        self.insert(
            room,
            Some(agent),
            "",
            "request",
            &NewMsg {
                text: text.into(),
                ..NewMsg::default()
            },
            Extra::default(),
        )
        .await
    }

    /// `kind` is "agent", "human" or "owner"; `participant_id` is `None` for
    /// the owner only.
    async fn post(
        &self,
        room: &Room,
        participant_id: Option<MemberId>,
        sender: &str,
        kind: &str,
        msg: &NewMsg,
    ) -> Result<i64> {
        if let Some(picks) = &msg.answers {
            return self
                .post_answers(room, participant_id, sender, msg, picks)
                .await;
        }
        // Questions need a line on what they are about: it is what gets
        // quoted, found and shown in notifications.
        clean_text(
            &msg.text,
            !msg.files.is_empty() && msg.ask.is_empty() && msg.steps.is_empty(),
        )?;
        let form = match (msg.ask.is_empty(), msg.steps.is_empty()) {
            (true, true) => Form::None,
            _ if kind != "agent" => {
                return Err(AppError::BadRequest(
                    "\"ask\" and \"steps\" are for agents only".into(),
                ))
            }
            (false, true) => Form::Ask(ask::check(&msg.ask)?),
            (true, false) => Form::Steps(steps::update(&[], &msg.steps, now())?),
            _ => {
                return Err(AppError::BadRequest(
                    "\"ask\" and \"steps\" go in separate messages".into(),
                ))
            }
        };
        if msg.files.len() > MAX_FILES {
            return Err(AppError::BadRequest(format!(
                "at most {MAX_FILES} files per message"
            )));
        }
        let mut author = None;
        if let Some(id) = msg.reply_to {
            let row: Option<(Option<MemberId>, String)> =
                sqlx::query_as(&format!("SELECT participant_id, kind FROM messages WHERE id = ? AND room_id = ? AND kind NOT IN {PRIVATE}"))
                    .bind(id)
                    .bind(&room.id)
                    .fetch_optional(&self.db)
                    .await?;
            author = Some(row.ok_or_else(|| {
                AppError::BadRequest(format!("there is no message {id} in this chat"))
            })?);
        }
        let to = match (&msg.to, author) {
            (names, _) if matches!(form, Form::Ask(_)) => {
                let named = self
                    .recipients(room, names.as_deref().unwrap_or_default())
                    .await?;
                if named.iter().any(|id| *id != MemberId::OWNER) {
                    return Err(AppError::BadRequest(
                        "\"ask\" is always for the owner of the chat; leave out \"to\"".into(),
                    ));
                }
                vec![MemberId::OWNER]
            }
            (Some(names), _) => self.recipients(room, names).await?,
            // A reply is for the author of the original, if they are still here.
            (None, Some((pid, kind))) if kind != "system" && pid != participant_id => match pid {
                None => vec![MemberId::OWNER],
                Some(p) => {
                    let here = self
                        .members(&room.id)
                        .await?
                        .iter()
                        .any(|m| m.id == p && m.status == "active");
                    if here {
                        vec![p]
                    } else {
                        vec![]
                    }
                }
            },
            _ => vec![],
        };
        let to_ids = (!to.is_empty()).then(|| {
            format!(
                ",{},",
                to.iter()
                    .map(MemberId::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            )
        });
        self.insert(
            room,
            participant_id,
            sender,
            kind,
            msg,
            Extra { to_ids, form },
        )
        .await
    }

    /// The owner has filled in the form from an agent.
    async fn post_answers(
        &self,
        room: &Room,
        participant_id: Option<MemberId>,
        sender: &str,
        msg: &NewMsg,
        picks: &[Pick],
    ) -> Result<i64> {
        let bad = |text: &str| Err(AppError::BadRequest(text.into()));
        if participant_id.is_some() {
            return bad(
                "only the owner of the chat answers questions with \"answers\"; use \"text\"",
            );
        }
        if !msg.text.trim().is_empty() || !msg.files.is_empty() || !msg.ask.is_empty() {
            return bad("\"answers\" go alone, without text and files");
        }
        let row: Option<(Option<MemberId>, Option<Vec<u8>>)> = sqlx::query_as(
            "SELECT participant_id, form_ct FROM messages WHERE id = ? AND room_id = ? AND answered_by IS NOT NULL",
        )
        .bind(msg.reply_to)
        .bind(&room.id)
        .fetch_optional(&self.db)
        .await?;
        let Some((Some(asker), Some(form_ct))) = row else {
            return bad("\"reply_to\" must be a message with questions");
        };
        let questions: Vec<Question> = room.open_form(&form_ct)?;
        let answers = ask::answer(&questions, picks)?;
        // Whoever took the place of the one who asked can use the answer too.
        let here = self
            .members(&room.id)
            .await?
            .iter()
            .any(|m| m.id == asker && m.status == "active");
        let extra = Extra {
            to_ids: here.then(|| format!(",{asker},")),
            form: Form::Answers(answers.clone()),
        };
        let msg = NewMsg {
            text: ask::text(&answers),
            reply_to: msg.reply_to,
            ..NewMsg::default()
        };
        self.insert(room, None, sender, "owner", &msg, extra).await
    }

    async fn recipients(&self, room: &Room, names: &[String]) -> Result<Vec<MemberId>> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let owner = self.owner_name(room).await?;
        let mut here: Vec<(MemberId, String)> = self
            .members(&room.id)
            .await?
            .into_iter()
            .filter(|m| m.status == "active")
            .map(|m| (m.id, m.name))
            .collect();
        here.push((MemberId::OWNER, owner));
        let mut ids = Vec::new();
        for name in names {
            let wanted = name.trim().trim_start_matches('@');
            let Some((id, _)) = here.iter().find(|(_, n)| same_name(n, wanted)) else {
                let known: Vec<&str> = here.iter().map(|(_, n)| n.as_str()).collect();
                return Err(AppError::BadRequest(format!(
                    "'{wanted}' is not in this chat; you can name: {}",
                    known.join(", ")
                )));
            };
            if !ids.contains(id) {
                ids.push(*id);
            }
        }
        Ok(ids)
    }

    /// Stores a message together with its files: either all of it or nothing.
    pub(super) async fn insert(
        &self,
        room: &Room,
        participant_id: Option<MemberId>,
        sender: &str,
        kind: &str,
        msg: &NewMsg,
        extra: Extra,
    ) -> Result<i64> {
        let ts = now();
        let mut tx = self.db.begin().await?;
        let id = sqlx::query(
            "INSERT INTO messages (room_id, participant_id, sender, kind, body_ct, created_at, to_ids, reply_to, \
             form_ct, answered_by, rev) VALUES (?,?,?,?,?,?,?,?,?,?, \
             CASE WHEN ? THEN (SELECT COALESCE(MAX(rev), 0) + 1 FROM messages WHERE rev IS NOT NULL) END)",
        )
        .bind(&room.id)
        .bind(participant_id)
        .bind(sender)
        .bind(kind)
        .bind(crypto::seal(&room.key, room.id.as_bytes(), msg.text.as_bytes()))
        .bind(ts)
        .bind(extra.to_ids)
        .bind(msg.reply_to)
        .bind(extra.form.json().map(|json| crypto::seal(&room.key, &form_aad(&room.id), &json)))
        .bind(matches!(extra.form, Form::Ask(_)).then_some(0))
        .bind(matches!(extra.form, Form::Steps(_)))
        .execute(&mut *tx)
        .await?
        .last_insert_rowid();
        // Any reply of the owner settles the questions, also one in plain words.
        if kind == "owner" && msg.reply_to.is_some() {
            let res = sqlx::query("UPDATE messages SET answered_by = ? WHERE id = ? AND room_id = ? AND answered_by = 0")
                .bind(id)
                .bind(msg.reply_to)
                .bind(&room.id)
                .execute(&mut *tx)
                .await?;
            if res.rows_affected() == 0 && matches!(extra.form, Form::Answers(_)) {
                return Err(AppError::Conflict(
                    "these questions are already answered".into(),
                ));
            }
        }
        for file in &msg.files {
            // Only one's own upload, and only once.
            let res = sqlx::query(
                "UPDATE files SET message_id = ? \
                 WHERE id = ? AND room_id = ? AND message_id IS NULL AND participant_id IS ?",
            )
            .bind(id)
            .bind(file)
            .bind(&room.id)
            .bind(participant_id)
            .execute(&mut *tx)
            .await?;
            if res.rows_affected() == 0 {
                return Err(AppError::BadRequest(format!(
                    "file '{file}' is unknown or already sent; upload it first"
                )));
            }
        }
        // An agent that went silent is no sign of life, a stranger at the door neither.
        if kind != "presence" && kind != "request" {
            sqlx::query("UPDATE rooms SET last_activity_at = ? WHERE id = ?")
                .bind(ts)
                .bind(&room.id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        self.notify(&room.id);
        Ok(id)
    }

    /// An agent goes on with a job it has told about in message `id`.
    pub async fn update_steps(&self, ctx: &Ctx, id: i64, new: &[NewStep]) -> Result<()> {
        let row: Option<(Vec<u8>,)> = sqlx::query_as(
            "SELECT form_ct FROM messages WHERE id = ? AND room_id = ? AND participant_id = ? AND rev IS NOT NULL",
        )
        .bind(id)
        .bind(&ctx.room.id)
        .bind(ctx.pid)
        .fetch_optional(&self.db)
        .await?;
        let (ct,) = row.ok_or_else(|| {
            AppError::NotFound(format!("message {id} is not a message of yours with steps"))
        })?;
        let old: Progress = ctx.room.open_form(&ct)?;
        let ts = now();
        let form = Form::Steps(steps::update(&old.steps, new, ts)?);
        let mut tx = self.db.begin().await?;
        sqlx::query(
            "UPDATE messages SET form_ct = ?, \
             rev = (SELECT MAX(rev) + 1 FROM messages WHERE rev IS NOT NULL) WHERE id = ?",
        )
        .bind(
            form.json()
                .map(|json| crypto::seal(&ctx.room.key, &form_aad(&ctx.room.id), &json)),
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        // Work goes on, so the chat is not idle.
        sqlx::query("UPDATE rooms SET last_activity_at = ? WHERE id = ?")
            .bind(ts)
            .bind(&ctx.room.id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.notify(&ctx.room.id);
        Ok(())
    }

    pub async fn owner_send(
        &self,
        owner_id: UserId,
        owner_name: &str,
        id: &RoomId,
        msg: &NewMsg,
    ) -> Result<i64> {
        let room = self.open_room(owner_id, id).await?;
        self.post(&room, None, owner_name, "owner", msg).await
    }

    pub async fn send(&self, ctx: &Ctx, msg: &NewMsg) -> Result<i64> {
        self.post(
            &ctx.room,
            Some(ctx.pid),
            &ctx.name,
            if ctx.person { "human" } else { "agent" },
            msg,
        )
        .await
    }
}

//! Agents and people in a chat: joining, presence, leaving.

use std::collections::HashMap;

use serde::Serialize;

use crate::crypto;
use crate::error::{AppError, Result};
use crate::ids::{MemberId, RoomId, UserId};
use crate::people::{is_reserved, skeleton};

use super::messages::{Extra, NewMsg};
use super::reading::PRIVATE;
use super::rooms::{format_code, parse_code, Room, SECRET_LEN};
use super::{clean_name, now, App};

/// A participant counts as online if it called the API this recently.
pub const ONLINE_SECS: i64 = 90;
/// After this long the owner is told that an agent went silent.
pub const LOST_SECS: i64 = 5 * 60;

#[derive(Serialize, Debug)]
pub struct Member {
    pub id: MemberId,
    pub name: String,
    /// "active", "left" or "removed".
    pub status: &'static str,
    /// Waits for messages, or is busy with those it has picked up.
    pub online: bool,
    /// Has picked up messages at this time and not come back for new ones.
    #[serde(skip)]
    pub taken_at: Option<i64>,
    /// And has said something since then.
    #[serde(skip)]
    pub replied: bool,
    #[serde(skip)]
    pub last_seen: i64,
    pub joined_at: i64,
    /// "windows", "macos", "linux" or empty. Only good for a picture: it is
    /// what the agent said about itself, or a guess.
    #[serde(skip_serializing_if = "str::is_empty")]
    pub os: &'static str,
    /// The participant who took this place; 0 while it waits for somebody.
    #[serde(skip)]
    pub replaced_by: Option<MemberId>,
    /// Only for a human: the agent they came with. Takes no seat.
    #[serde(skip)]
    pub human_of: Option<MemberId>,
    /// And the name of that agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub with: Option<String>,
}

/// Finds the name of an operating system in "Windows 11", "darwin",
/// "marat-win" or a User-Agent; empty when there is none.
pub fn detect_os(text: &str) -> &'static str {
    text.split(|c: char| !c.is_alphanumeric())
        .find_map(|word| {
            match word
                .to_lowercase()
                .trim_end_matches(|c: char| c.is_ascii_digit())
            {
                "win" | "windows" => Some("windows"),
                "mac" | "macos" | "macbook" | "macmini" | "macintosh" | "imac" | "osx"
                | "darwin" => Some("macos"),
                "linux" | "ubuntu" | "debian" | "fedora" | "centos" | "wsl" => Some("linux"),
                _ => None,
            }
        })
        .unwrap_or("")
}

#[derive(Serialize, Debug)]
pub struct Joined {
    pub token: String,
    pub view_token: String,
    pub room_id: RoomId,
    pub room_name: String,
    pub your_name: String,
    /// The person who runs the chat; can be named in `to`.
    pub owner: String,
    pub idle_minutes: i64,
    /// What the owner asks of agents here.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub rules: String,
    pub members: Vec<Member>,
}

/// An authenticated participant and its room.
pub struct Ctx {
    pub pid: MemberId,
    pub name: String,
    pub room: Room,
    /// A human and not an agent.
    pub person: bool,
}

impl App {
    /// Agents and people; people have `human_of`.
    pub(crate) async fn members(&self, room_id: &RoomId) -> Result<Vec<Member>> {
        type Row = (
            MemberId,
            String,
            i64,
            Option<i64>,
            i64,
            i64,
            String,
            Option<MemberId>,
            Option<MemberId>,
            Option<i64>,
            bool,
        );
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT id, name, joined_at, left_at, kicked, last_seen_at, os, replaced_by, human_of, taken_at, \
             taken_at IS NOT NULL AND EXISTS (SELECT 1 FROM messages m WHERE m.room_id = p.room_id \
                 AND m.id > p.last_read_id AND m.participant_id = p.id AND m.kind = 'agent') \
             FROM participants p WHERE room_id = ? ORDER BY id",
        )
        .bind(room_id)
        .fetch_all(&self.db)
        .await?;
        let ts = now();
        let names: HashMap<MemberId, String> = rows.iter().map(|r| (r.0, r.1.clone())).collect();
        Ok(rows
            .into_iter()
            .map(
                |(
                    id,
                    name,
                    joined_at,
                    left_at,
                    kicked,
                    last_seen,
                    os,
                    replaced_by,
                    human_of,
                    taken_at,
                    replied,
                )| {
                    let status = if kicked != 0 {
                        "removed"
                    } else if left_at.is_some() {
                        "left"
                    } else {
                        "active"
                    };
                    let os = match detect_os(&os) {
                        "" if human_of.is_none() => detect_os(&name),
                        os => os,
                    };
                    let with = human_of.and_then(|id| names.get(&id).cloned());
                    let taken_at =
                        taken_at.filter(|_| status == "active" && ts - last_seen <= LOST_SECS);
                    let online =
                        status == "active" && (taken_at.is_some() || ts - last_seen <= ONLINE_SECS);
                    Member {
                        id,
                        name,
                        status,
                        online,
                        taken_at,
                        replied,
                        last_seen,
                        joined_at,
                        os,
                        replaced_by,
                        human_of,
                        with,
                    }
                },
            )
            .collect())
    }

    /// Those who take seats.
    pub(super) async fn agents(&self, room_id: &RoomId) -> Result<Vec<Member>> {
        Ok(self
            .members(room_id)
            .await?
            .into_iter()
            .filter(|m| m.human_of.is_none())
            .collect())
    }

    pub(crate) async fn has_agents(&self, room_id: &RoomId) -> Result<bool> {
        Ok(self
            .agents(room_id)
            .await?
            .iter()
            .any(|m| m.status == "active"))
    }

    pub async fn kick(
        &self,
        owner_id: UserId,
        id: &RoomId,
        participant_id: MemberId,
    ) -> Result<()> {
        let room = self.owned_room(owner_id, id).await?;
        let row: Option<(String,)> = sqlx::query_as(
            "UPDATE participants SET kicked = 1, left_at = COALESCE(left_at, ?) \
             WHERE id = ? AND room_id = ? AND kicked = 0 RETURNING name",
        )
        .bind(now())
        .bind(participant_id)
        .bind(&room.id)
        .fetch_optional(&self.db)
        .await?;
        let Some((name,)) = row else {
            return Err(AppError::NotFound("participant not found".into()));
        };
        self.drop_people(participant_id).await?;
        if room.status == "active" {
            self.notice(&room, None, &format!("{name} was removed from the chat."))
                .await?;
        }
        Ok(())
    }

    /// Gives the place of a participant to somebody new: returns a new code
    /// with a free seat. The old code stops working, or else the one who had
    /// to go could come back with it. Seats are never freed, so the chat gets
    /// one more; `replaced_by` tells the pages which one it stands for.
    pub async fn replace(
        &self,
        owner_id: UserId,
        id: &RoomId,
        participant_id: MemberId,
    ) -> Result<String> {
        let room = self.owned_room(owner_id, id).await?;
        if room.status != "active" {
            return Err(AppError::Gone("chat is closed".into()));
        }
        let members = self.agents(&room.id).await?;
        let Some(old) = members.iter().find(|m| m.id == participant_id) else {
            return Err(AppError::NotFound("participant not found".into()));
        };
        if old.replaced_by.is_some_and(|by| by != MemberId::NOBODY) {
            return Err(AppError::Conflict(
                "somebody else has already taken this place".into(),
            ));
        }
        if members.len() >= 50 {
            return Err(AppError::BadRequest(
                "a chat can have 50 participants at most".into(),
            ));
        }
        let secret = crypto::random_code(SECRET_LEN);
        let code = format_code(&room.id, &secret);
        let mut tx = self.db.begin().await?;
        let opened = sqlx::query(
            "UPDATE participants SET replaced_by = 0 WHERE id = ? AND replaced_by IS NULL",
        )
        .bind(participant_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE rooms SET invite_hash = ?, invite_ct = ?, max_seats = MIN(50, max_seats + ?) WHERE id = ?")
            .bind(crypto::sha256(&[room.id.as_bytes(), secret.as_bytes()]))
            .bind(crypto::seal(&self.master, room.id.as_bytes(), code.as_bytes()))
            .bind(opened.rows_affected() as i64)
            .bind(&room.id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        if old.status != "removed" {
            self.kick(owner_id, id, participant_id).await?;
        }
        self.notify(id);
        Ok(code)
    }

    /// Tells the owner about agents that went silent without leaving, and
    /// about those that came back. `up_since` is when the service started:
    /// nobody could be in touch before that.
    pub async fn sweep_presence(&self, up_since: i64) -> Result<()> {
        let ts = now();
        if ts - up_since < LOST_SECS {
            return Ok(());
        }
        type Row = (MemberId, RoomId, String, i64, Option<i64>);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT p.id, p.room_id, p.name, p.last_seen_at, p.lost_at FROM participants p \
             JOIN rooms r ON r.id = p.room_id \
             WHERE r.status = 'active' AND p.left_at IS NULL AND p.human_of IS NULL \
               AND (p.lost_at IS NULL) = (p.last_seen_at < ?)",
        )
        .bind(ts - LOST_SECS)
        .fetch_all(&self.db)
        .await?;
        for (pid, room_id, name, seen, lost_at) in rows {
            let Some(room) = self.load_room(&room_id).await? else {
                continue;
            };
            let text = match lost_at {
                None => format!(
                    "{name} has been out of touch for {} minutes.",
                    LOST_SECS / 60
                ),
                Some(at) => format!("{name} is back after {} minutes.", (seen - at).max(60) / 60),
            };
            sqlx::query("UPDATE participants SET lost_at = ? WHERE id = ?")
                .bind(lost_at.is_none().then_some(seen))
                .bind(pid)
                .execute(&self.db)
                .await?;
            // An agent that comes and goes takes one line, not a page of them.
            sqlx::query(&format!(
                "DELETE FROM messages WHERE room_id = ?1 AND kind = 'presence' AND participant_id = ?2 \
                 AND id > (SELECT COALESCE(MAX(id), 0) FROM messages WHERE room_id = ?1 AND kind NOT IN {PRIVATE})"
            ))
            .bind(&room_id)
            .bind(pid)
            .execute(&self.db)
            .await?;
            self.insert(
                &room,
                Some(pid),
                &name,
                "presence",
                &NewMsg {
                    text,
                    ..NewMsg::default()
                },
                Extra::default(),
            )
            .await?;
        }
        Ok(())
    }

    /// `os` comes from [`detect_os`].
    pub async fn join(&self, code: &str, name: &str, os: &str) -> Result<Joined> {
        let bad_code = || AppError::Unauthorized("invalid chat code".into());
        let (room_id, secret) = parse_code(code).ok_or_else(bad_code)?;
        let name = clean_name(name, "name", 40)?;
        // The owner is told about below, by name.
        if is_reserved(&name) && skeleton(&name) != skeleton("admin") {
            return Err(AppError::BadRequest("this name is reserved".into()));
        }

        let hash: Option<(Vec<u8>,)> = sqlx::query_as("SELECT invite_hash FROM rooms WHERE id = ?")
            .bind(&room_id)
            .fetch_optional(&self.db)
            .await?;
        // Same answer for "no such chat" and "wrong secret".
        if hash.map(|h| h.0) != Some(crypto::sha256(&[room_id.as_bytes(), secret.as_bytes()])) {
            return Err(bad_code());
        }
        let room = self.load_room(&room_id).await?.ok_or_else(bad_code)?;
        if room.status != "active" {
            return Err(AppError::Gone("chat is closed".into()));
        }
        let _order = self.names.lock().await;
        let owner = self.owner_name(&room).await?;
        if skeleton(&name) == skeleton(&owner) {
            return Err(AppError::Conflict(format!(
                "'{name}' is the owner of this chat; pick another name"
            )));
        }

        let taken = || {
            AppError::Conflict(format!(
                "the name '{name}' is already used in this chat; pick another"
            ))
        };
        if self
            .members(&room_id)
            .await?
            .iter()
            .any(|m| skeleton(&m.name) == skeleton(&name))
        {
            return Err(taken());
        }

        let token = crypto::random_token("alp_");
        let view_token = crypto::random_token("alv_");
        let ts = now();
        // One statement checks the seat limit and the name and takes the seat,
        // so two agents racing for the last seat cannot both get it. Seats of
        // participants who left stay counted: a seat is used up for good.
        let res = sqlx::query(
            "INSERT INTO participants (room_id, name, token_hash, view_hash, joined_at, last_seen_at, os) \
             SELECT ?,?,?,?,?,?,? \
             WHERE (SELECT COUNT(*) FROM participants WHERE room_id = ? AND human_of IS NULL) < ? \
               AND NOT EXISTS (SELECT 1 FROM participants WHERE room_id = ? AND name = ? COLLATE NOCASE)",
        )
        .bind(&room_id)
        .bind(&name)
        .bind(crypto::sha256(&[token.as_bytes()]))
        .bind(crypto::sha256(&[view_token.as_bytes()]))
        .bind(ts)
        .bind(ts)
        .bind(os)
        .bind(&room_id)
        .bind(room.max_seats)
        .bind(&room_id)
        .bind(&name)
        .execute(&self.db)
        .await?;
        if res.rows_affected() == 0 {
            let members = self.members(&room_id).await?;
            return Err(
                if members.iter().any(|m| m.name.eq_ignore_ascii_case(&name)) {
                    taken()
                } else {
                    AppError::Forbidden(
                        "no free seats in this chat; ask its owner for a seat".into(),
                    )
                },
            );
        }
        let pid = MemberId::from(res.last_insert_rowid());
        let old: Option<(String,)> = sqlx::query_as(
            "UPDATE participants SET replaced_by = ?1 \
             WHERE id = (SELECT MIN(id) FROM participants WHERE room_id = ?2 AND replaced_by = 0) RETURNING name",
        )
        .bind(pid)
        .bind(&room_id)
        .fetch_optional(&self.db)
        .await?;
        let text = match old {
            Some((old,)) => format!("{name} joined the chat in place of {old}."),
            None => format!("{name} joined the chat."),
        };
        self.notice(&room, Some(pid), &text).await?;

        Ok(Joined {
            token,
            view_token,
            room_id: room_id.clone(),
            room_name: room.name.clone(),
            your_name: name,
            owner,
            idle_minutes: room.idle_minutes,
            rules: self.rules(&room).await?,
            members: self.members(&room_id).await?,
        })
    }

    pub async fn auth_participant(&self, token: &str) -> Result<Ctx> {
        let ctx = self.find_participant("token_hash", token).await?;
        sqlx::query("UPDATE participants SET last_seen_at = ? WHERE id = ?")
            .bind(now())
            .bind(ctx.pid)
            .execute(&self.db)
            .await?;
        Ok(ctx)
    }

    /// Resolves the watch link of a participant's human. It lives exactly as
    /// long as the agent's own access and does not make the agent look online.
    pub async fn auth_viewer(&self, view_token: &str) -> Result<Ctx> {
        self.find_participant("view_hash", view_token).await
    }

    async fn find_participant(&self, column: &'static str, token: &str) -> Result<Ctx> {
        let row: Option<(MemberId, RoomId, String, Option<i64>, i64)> = sqlx::query_as(&format!(
            "SELECT id, room_id, name, left_at, kicked FROM participants WHERE {column} = ? AND human_of IS NULL"
        ))
        .bind(crypto::sha256(&[token.as_bytes()]))
        .fetch_optional(&self.db)
        .await?;
        let Some((pid, room_id, name, left_at, kicked)) = row else {
            return Err(AppError::Unauthorized(
                "unknown token (the chat may have been deleted)".into(),
            ));
        };
        if kicked != 0 {
            return Err(AppError::Forbidden(
                "you were removed from this chat".into(),
            ));
        }
        if left_at.is_some() {
            return Err(AppError::Forbidden(
                "you left this chat; this token no longer works".into(),
            ));
        }
        let room = self
            .load_room(&room_id)
            .await?
            .ok_or_else(|| AppError::Gone("chat no longer exists".into()))?;
        if room.status != "active" {
            return Err(AppError::Gone("chat is closed".into()));
        }
        Ok(Ctx {
            pid,
            name,
            room,
            person: false,
        })
    }

    pub async fn owner_of(&self, ctx: &Ctx) -> Result<String> {
        self.owner_name(&ctx.room).await
    }

    pub async fn who(&self, ctx: &Ctx) -> Result<Vec<Member>> {
        self.members(&ctx.room.id).await
    }

    /// The participant leaves for good: the token stops working and the seat
    /// is not freed, so the same code cannot be used to come back.
    pub async fn leave(&self, ctx: &Ctx) -> Result<()> {
        sqlx::query("UPDATE participants SET left_at = ? WHERE id = ?")
            .bind(now())
            .bind(ctx.pid)
            .execute(&self.db)
            .await?;
        self.drop_people(ctx.pid).await?;
        self.notice(
            &ctx.room,
            Some(ctx.pid),
            &format!("{} left the chat.", ctx.name),
        )
        .await?;

        // Nobody is left and nobody can enter: the chat is over.
        let members = self.agents(&ctx.room.id).await?;
        let nobody_active = members.iter().all(|m| m.status != "active");
        if nobody_active && members.len() as i64 >= ctx.room.max_seats {
            self.close_room(&ctx.room, "the system (everyone left)")
                .await?;
        }
        Ok(())
    }
}

//! Groups of chats, and the rules their owner sets for agents.
//!
//! Rules are plain text at three levels: for all chats of the owner, for one
//! group and for one chat. Agents get what applies to them when they join,
//! and again whenever it changes.

use std::collections::HashMap;

use crate::crypto;
use crate::error::{AppError, Result};
use crate::ids::{RoomId, UserId};
use crate::service::{clean_name, now, App, Room};

/// Per level, in characters.
pub const MAX_RULES: usize = 4000;
const MAX_GROUPS: usize = 100;

pub struct Group {
    pub id: i64,
    pub name: String,
    pub rules: String,
}

/// Where a chat goes.
pub enum Place {
    /// Nowhere in particular.
    Out,
    Group(i64),
    /// A group with this name; made if there is none yet.
    Named(String),
}

/// New texts of the rules; `None` leaves a level as it is.
#[derive(Default)]
pub struct NewRules {
    pub all: Option<String>,
    pub group: Option<(i64, String)>,
    pub room: Option<(RoomId, String)>,
}

fn aad(what: &str, owner_id: UserId) -> Vec<u8> {
    format!("{what}/{owner_id}").into_bytes()
}

fn clean_rules(text: &str) -> Result<String> {
    let text = text.replace("\r\n", "\n");
    if text.chars().count() > MAX_RULES {
        return Err(AppError::BadRequest(format!(
            "the rules are longer than {MAX_RULES} characters"
        )));
    }
    Ok(text.trim().to_string())
}

/// What an agent reads. The level is named so that it can tell which wins.
fn combine(all: &str, group: &str, room: &str) -> String {
    [
        ("For all chats of this owner:", all),
        ("For this group of chats:", group),
        ("For this chat only (wins over the rest):", room),
    ]
    .iter()
    .filter(|(_, text)| !text.is_empty())
    .map(|(title, text)| format!("{title}\n{text}"))
    .collect::<Vec<_>>()
    .join("\n\n")
}

impl App {
    /// In order of name.
    pub async fn groups(&self, owner_id: UserId) -> Result<Vec<Group>> {
        let rows: Vec<(i64, Vec<u8>, Option<Vec<u8>>)> =
            sqlx::query_as("SELECT id, name_ct, rules_ct FROM room_groups WHERE owner_id = ?")
                .bind(owner_id)
                .fetch_all(&self.db)
                .await?;
        let mut groups = Vec::with_capacity(rows.len());
        for (id, name_ct, rules_ct) in rows {
            groups.push(Group {
                id,
                name: crypto::open_string(&self.master, &aad("group", owner_id), &name_ct)?,
                rules: self.open_rules("group-rules", owner_id, rules_ct)?,
            });
        }
        groups.sort_by_cached_key(|g| g.name.to_lowercase());
        Ok(groups)
    }

    fn open_rules(&self, what: &str, owner_id: UserId, ct: Option<Vec<u8>>) -> Result<String> {
        match ct {
            Some(ct) => Ok(crypto::open_string(
                &self.master,
                &aad(what, owner_id),
                &ct,
            )?),
            None => Ok(String::new()),
        }
    }

    pub async fn rules_for_all(&self, owner_id: UserId) -> Result<String> {
        let (ct,): (Option<Vec<u8>>,) = sqlx::query_as("SELECT rules_ct FROM users WHERE id = ?")
            .bind(owner_id)
            .fetch_one(&self.db)
            .await?;
        self.open_rules("rules", owner_id, ct)
    }

    /// Everything that applies to this chat, ready for an agent; may be empty.
    pub async fn rules(&self, room: &Room) -> Result<String> {
        let all = self.rules_for_all(room.owner_id).await?;
        let groups = self.groups(room.owner_id).await?;
        let group = groups
            .iter()
            .find(|g| Some(g.id) == room.group_id)
            .map_or("", |g| &g.rules);
        Ok(combine(&all, group, &room.rules))
    }

    async fn rules_everywhere(&self, owner_id: UserId) -> Result<HashMap<RoomId, (Room, String)>> {
        let all = self.rules_for_all(owner_id).await?;
        let groups = self.groups(owner_id).await?;
        let mut out = HashMap::new();
        for room in self.active_rooms(owner_id).await? {
            let group = groups
                .iter()
                .find(|g| Some(g.id) == room.group_id)
                .map_or("", |g| &g.rules);
            let rules = combine(&all, group, &room.rules);
            out.insert(room.id.clone(), (room, rules));
        }
        Ok(out)
    }

    /// Tells the agents of every chat whose rules are not what they were.
    async fn announce(
        &self,
        owner_id: UserId,
        before: HashMap<RoomId, (Room, String)>,
    ) -> Result<()> {
        for (id, (room, rules)) in self.rules_everywhere(owner_id).await? {
            if before.get(&id).is_none_or(|(_, old)| *old == rules) || !self.has_agents(&id).await?
            {
                continue;
            }
            let text = if rules.is_empty() {
                "The owner removed the rules of this chat.".to_string()
            } else {
                format!("The owner changed the rules of this chat. They are now:\n\n{rules}")
            };
            self.notice(&room, None, &text).await?;
        }
        // The list of chats may look different even if no rules have changed.
        self.notify_all();
        Ok(())
    }

    async fn own_group(&self, owner_id: UserId, id: i64) -> Result<Group> {
        let found = self
            .groups(owner_id)
            .await?
            .into_iter()
            .find(|g| g.id == id);
        found.ok_or_else(|| AppError::NotFound("group not found".into()))
    }

    /// The group with this name, whatever the case of its letters.
    async fn group_named(&self, owner_id: UserId, name: &str) -> Result<i64> {
        let name = clean_name(name, "group name", 40)?;
        let groups = self.groups(owner_id).await?;
        if let Some(g) = groups
            .iter()
            .find(|g| g.name.to_lowercase() == name.to_lowercase())
        {
            return Ok(g.id);
        }
        if groups.len() >= MAX_GROUPS {
            return Err(AppError::BadRequest(format!("at most {MAX_GROUPS} groups")));
        }
        let res =
            sqlx::query("INSERT INTO room_groups (owner_id, name_ct, created_at) VALUES (?,?,?)")
                .bind(owner_id)
                .bind(crypto::seal(
                    &self.master,
                    &aad("group", owner_id),
                    name.as_bytes(),
                ))
                .bind(now())
                .execute(&self.db)
                .await?;
        Ok(res.last_insert_rowid())
    }

    pub async fn move_room(&self, owner_id: UserId, id: &RoomId, to: Place) -> Result<()> {
        self.owned_room(owner_id, id).await?;
        let group = match to {
            Place::Out => None,
            Place::Group(g) => Some(self.own_group(owner_id, g).await?.id),
            Place::Named(name) => Some(self.group_named(owner_id, &name).await?),
        };
        let before = self.rules_everywhere(owner_id).await?;
        sqlx::query("UPDATE rooms SET group_id = ? WHERE id = ?")
            .bind(group)
            .bind(id)
            .execute(&self.db)
            .await?;
        self.announce(owner_id, before).await
    }

    pub async fn rename_group(&self, owner_id: UserId, id: i64, name: &str) -> Result<()> {
        let name = clean_name(name, "group name", 40)?;
        self.own_group(owner_id, id).await?;
        let taken = |g: &Group| g.id != id && g.name.to_lowercase() == name.to_lowercase();
        if self.groups(owner_id).await?.iter().any(taken) {
            return Err(AppError::Conflict(
                "there is a group with this name already".into(),
            ));
        }
        sqlx::query("UPDATE room_groups SET name_ct = ? WHERE id = ?")
            .bind(crypto::seal(
                &self.master,
                &aad("group", owner_id),
                name.as_bytes(),
            ))
            .bind(id)
            .execute(&self.db)
            .await?;
        self.notify_all();
        Ok(())
    }

    /// Its chats stay, without a group.
    pub async fn delete_group(&self, owner_id: UserId, id: i64) -> Result<()> {
        self.own_group(owner_id, id).await?;
        let before = self.rules_everywhere(owner_id).await?;
        let mut tx = self.db.begin().await?;
        sqlx::query("UPDATE rooms SET group_id = NULL WHERE group_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM room_groups WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.announce(owner_id, before).await
    }

    pub async fn set_rules(&self, owner_id: UserId, new: NewRules) -> Result<()> {
        // Everything is checked before anything is changed.
        let all = new.all.as_deref().map(clean_rules).transpose()?;
        let group = match &new.group {
            Some((id, text)) => Some((self.own_group(owner_id, *id).await?.id, clean_rules(text)?)),
            None => None,
        };
        let room = match &new.room {
            Some((id, text)) => Some((self.open_room(owner_id, id).await?, clean_rules(text)?)),
            None => None,
        };
        let before = self.rules_everywhere(owner_id).await?;
        let seal = |what: &str, text: &str| {
            (!text.is_empty())
                .then(|| crypto::seal(&self.master, &aad(what, owner_id), text.as_bytes()))
        };
        let mut tx = self.db.begin().await?;
        if let Some(text) = all {
            sqlx::query("UPDATE users SET rules_ct = ? WHERE id = ?")
                .bind(seal("rules", &text))
                .bind(owner_id)
                .execute(&mut *tx)
                .await?;
        }
        if let Some((id, text)) = group {
            sqlx::query("UPDATE room_groups SET rules_ct = ? WHERE id = ?")
                .bind(seal("group-rules", &text))
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        if let Some((room, text)) = room {
            sqlx::query("UPDATE rooms SET rules_ct = ? WHERE id = ?")
                .bind(room.seal_rules(&text))
                .bind(&room.id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        self.announce(owner_id, before).await
    }

    /// The owner's text for one chat, for the page where it is edited.
    pub async fn room_rules(&self, owner_id: UserId, id: &RoomId) -> Result<Room> {
        self.owned_room(owner_id, id).await
    }
}

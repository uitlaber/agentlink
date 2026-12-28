//! Chats: their keys, codes and settings.

use serde::Serialize;

use crate::crypto::{self, Key32};
use crate::error::{AppError, Result};
use crate::ids::{RoomId, UserId};

use super::members::Member;
use super::messages::form_aad;
use super::{clean_name, now, App};

const ROOM_ID_LEN: usize = 6;
pub(super) const SECRET_LEN: usize = 20; // 100 bits
pub const DAY_MINUTES: i64 = 24 * 60;

#[derive(Serialize, Debug)]
pub struct RoomInfo {
    pub id: RoomId,
    pub name: String,
    pub status: String,
    pub seats: i64,
    pub seats_used: i64,
    /// How many of these seats were given to somebody else.
    #[serde(skip)]
    pub replaced: i64,
    pub online: i64,
    #[serde(skip)]
    pub group: Option<i64>,
    /// Messages of agents the owner has not seen yet.
    pub unread: i64,
    /// Questions of agents who are here that the owner has not answered.
    pub waiting: i64,
    /// People who ask to write.
    pub requests: i64,
    pub delete_on_close: bool,
    /// Closes by itself after this long without messages; 0 is never.
    pub idle_minutes: i64,
    pub created_at: i64,
    pub last_activity_at: i64,
    pub closed_at: Option<i64>,
}

#[derive(Serialize, Debug)]
pub struct RoomDetail {
    #[serde(flatten)]
    pub info: RoomInfo,
    /// Invite code; absent once the chat is closed.
    pub code: Option<String>,
    pub members: Vec<Member>,
}

pub struct NewRoom {
    pub name: String,
    pub seats: i64,
    /// Closes by itself after this long without messages; 0 is never.
    pub idle_minutes: i64,
    pub delete_on_close: bool,
}

/// A room row with its key and name already decrypted.
#[derive(Clone)]
pub struct Room {
    pub id: RoomId,
    pub owner_id: UserId,
    pub name: String,
    pub status: String,
    pub max_seats: i64,
    pub delete_on_close: bool,
    /// Closes by itself after this long without messages; 0 is never.
    pub idle_minutes: i64,
    pub created_at: i64,
    pub last_activity_at: i64,
    pub closed_at: Option<i64>,
    pub group_id: Option<i64>,
    /// Only those for this very chat; see [`App::rules`] for all of them.
    pub rules: String,
    pub(super) key: Key32,
    invite: Option<String>,
}

impl Room {
    fn rules_aad(id: &RoomId) -> Vec<u8> {
        format!("{id}/rules").into_bytes()
    }

    pub(crate) fn seal_rules(&self, text: &str) -> Option<Vec<u8>> {
        (!text.is_empty())
            .then(|| crypto::seal(&self.key, &Self::rules_aad(&self.id), text.as_bytes()))
    }

    /// The text of a message of this chat.
    pub(super) fn open_form<T: serde::de::DeserializeOwned>(&self, ct: &[u8]) -> Result<T> {
        let json = crypto::open(&self.key, &form_aad(&self.id), ct)?;
        serde_json::from_slice(&json).map_err(|e| AppError::Internal(e.into()))
    }

    pub(crate) fn open_text(&self, ct: &[u8]) -> Result<String> {
        Ok(crypto::open_string(&self.key, self.id.as_bytes(), ct)?)
    }
}

#[derive(sqlx::FromRow)]
struct RawRoom {
    id: RoomId,
    owner_id: UserId,
    name_ct: Vec<u8>,
    key_ct: Vec<u8>,
    invite_ct: Option<Vec<u8>>,
    max_seats: i64,
    status: String,
    delete_on_close: i64,
    idle_minutes: i64,
    created_at: i64,
    last_activity_at: i64,
    closed_at: Option<i64>,
    group_id: Option<i64>,
    rules_ct: Option<Vec<u8>>,
}

const ROOM_COLS: &str = "id, owner_id, name_ct, key_ct, invite_ct, max_seats, status, \
     delete_on_close, COALESCE(idle_minutes, idle_days * 1440) AS idle_minutes, created_at, last_activity_at, closed_at, group_id, rules_ct";

pub(super) fn format_code(id: &RoomId, secret: &str) -> String {
    let groups: Vec<&str> = (0..SECRET_LEN)
        .step_by(5)
        .map(|i| &secret[i..i + 5])
        .collect();
    format!("{id}-{}", groups.join("-"))
}

/// Splits an invite code into (room id, secret). Dashes, spaces and letter
/// case are ignored so a code survives being retyped or pasted with noise.
pub(super) fn parse_code(code: &str) -> Option<(RoomId, String)> {
    let clean: String = code
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if clean.len() != ROOM_ID_LEN + SECRET_LEN || !clean.chars().all(crypto::is_code_char) {
        return None;
    }
    Some((
        clean[..ROOM_ID_LEN].to_string().into(),
        clean[ROOM_ID_LEN..].to_string(),
    ))
}

impl App {
    fn decode_room(&self, raw: RawRoom) -> Result<Room> {
        let key: Key32 = crypto::open(&self.master, raw.id.as_bytes(), &raw.key_ct)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("room key has wrong length"))?;
        let name = crypto::open_string(&key, raw.id.as_bytes(), &raw.name_ct)?;
        let invite = match &raw.invite_ct {
            Some(ct) => Some(crypto::open_string(&self.master, raw.id.as_bytes(), ct)?),
            None => None,
        };
        let rules = match &raw.rules_ct {
            Some(ct) => crypto::open_string(&key, &Room::rules_aad(&raw.id), ct)?,
            None => String::new(),
        };
        Ok(Room {
            group_id: raw.group_id,
            rules,
            id: raw.id,
            owner_id: raw.owner_id,
            name,
            status: raw.status,
            max_seats: raw.max_seats,
            delete_on_close: raw.delete_on_close != 0,
            idle_minutes: raw.idle_minutes,
            created_at: raw.created_at,
            last_activity_at: raw.last_activity_at,
            closed_at: raw.closed_at,
            key,
            invite,
        })
    }

    pub(super) async fn load_room(&self, id: &RoomId) -> Result<Option<Room>> {
        let raw: Option<RawRoom> =
            sqlx::query_as(&format!("SELECT {ROOM_COLS} FROM rooms WHERE id = ?"))
                .bind(id)
                .fetch_optional(&self.db)
                .await?;
        raw.map(|r| self.decode_room(r)).transpose()
    }

    pub(crate) async fn owned_room(&self, owner_id: UserId, id: &RoomId) -> Result<Room> {
        match self.load_room(id).await? {
            Some(r) if r.owner_id == owner_id => Ok(r),
            _ => Err(AppError::NotFound("chat not found".into())),
        }
    }

    /// Creates a chat and returns (room id, invite code).
    pub async fn create_room(&self, owner_id: UserId, new: NewRoom) -> Result<(RoomId, String)> {
        let name = clean_name(&new.name, "chat name", 80)?;
        if !(2..=50).contains(&new.seats) {
            return Err(AppError::BadRequest(
                "seats must be between 2 and 50".into(),
            ));
        }
        if new.idle_minutes != 0 && !(5..=365 * DAY_MINUTES).contains(&new.idle_minutes) {
            return Err(AppError::BadRequest(
                "the idle limit must be 0 (never) or from 5 minutes to 365 days".into(),
            ));
        }
        self.check_chats(owner_id).await?;
        let key = crypto::random_bytes::<32>();
        let secret = crypto::random_code(SECRET_LEN);
        let ts = now();
        loop {
            let id = RoomId::from(crypto::random_code(ROOM_ID_LEN));
            let code = format_code(&id, &secret);
            let res = sqlx::query(
                "INSERT OR IGNORE INTO rooms (id, owner_id, name_ct, key_ct, invite_hash, invite_ct, \
                 max_seats, delete_on_close, idle_minutes, created_at, last_activity_at) \
                 VALUES (?,?,?,?,?,?,?,?,?,?,?)",
            )
            .bind(&id)
            .bind(owner_id)
            .bind(crypto::seal(&key, id.as_bytes(), name.as_bytes()))
            .bind(crypto::seal(&self.master, id.as_bytes(), &key))
            .bind(crypto::sha256(&[id.as_bytes(), secret.as_bytes()]))
            .bind(crypto::seal(&self.master, id.as_bytes(), code.as_bytes()))
            .bind(new.seats)
            .bind(new.delete_on_close as i64)
            .bind(new.idle_minutes)
            .bind(ts)
            .bind(ts)
            .execute(&self.db)
            .await?;
            // rows_affected == 0 means the random id collided; try another.
            if res.rows_affected() == 1 {
                self.notify(&id);
                return Ok((id, code));
            }
        }
    }

    async fn room_info(&self, room: &Room) -> Result<RoomInfo> {
        let members = self.agents(&room.id).await?;
        let (unread,): (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM messages WHERE room_id = ?1 AND kind IN ('agent', 'human') \
             AND id > (SELECT owner_read_id FROM rooms WHERE id = ?1)",
        )
        .bind(&room.id)
        .fetch_one(&self.db)
        .await?;
        let waiting = self
            .waiting(&room.id)
            .await?
            .iter()
            .filter(|w| w.here)
            .count() as i64;
        Ok(RoomInfo {
            unread,
            waiting: if room.status == "active" { waiting } else { 0 },
            requests: self.requests(&room.id).await?.len() as i64,
            id: room.id.clone(),
            name: room.name.clone(),
            status: room.status.clone(),
            seats: room.max_seats,
            seats_used: members.len() as i64,
            replaced: members.iter().filter(|m| m.replaced_by.is_some()).count() as i64,
            online: members.iter().filter(|m| m.online).count() as i64,
            group: room.group_id,
            delete_on_close: room.delete_on_close,
            idle_minutes: room.idle_minutes,
            created_at: room.created_at,
            last_activity_at: room.last_activity_at,
            closed_at: room.closed_at,
        })
    }

    /// Active ones first, then by the last activity.
    pub(crate) async fn all_rooms(&self, owner_id: UserId) -> Result<Vec<Room>> {
        let raws: Vec<RawRoom> = sqlx::query_as(&format!(
            "SELECT {ROOM_COLS} FROM rooms WHERE owner_id = ? ORDER BY status = 'closed', last_activity_at DESC"
        ))
        .bind(owner_id)
        .fetch_all(&self.db)
        .await?;
        raws.into_iter().map(|raw| self.decode_room(raw)).collect()
    }

    pub(crate) async fn active_rooms(&self, owner_id: UserId) -> Result<Vec<Room>> {
        Ok(self
            .all_rooms(owner_id)
            .await?
            .into_iter()
            .filter(|r| r.status == "active")
            .collect())
    }

    pub async fn list_rooms(&self, owner_id: UserId) -> Result<Vec<RoomInfo>> {
        let mut out = Vec::new();
        for room in self.all_rooms(owner_id).await? {
            out.push(self.room_info(&room).await?);
        }
        Ok(out)
    }

    pub async fn room_detail(&self, owner_id: UserId, id: &RoomId) -> Result<RoomDetail> {
        let room = self.owned_room(owner_id, id).await?;
        Ok(RoomDetail {
            info: self.room_info(&room).await?,
            code: room.invite.clone(),
            members: self.members(&room.id).await?,
        })
    }

    pub async fn set_seats(&self, owner_id: UserId, id: &RoomId, seats: i64) -> Result<()> {
        let room = self.owned_room(owner_id, id).await?;
        if room.status != "active" {
            return Err(AppError::Gone("chat is closed".into()));
        }
        let used = self.agents(&room.id).await?.len() as i64;
        if seats < used.max(2) || seats > 50 {
            return Err(AppError::BadRequest(format!(
                "seats must be between {} and 50",
                used.max(2)
            )));
        }
        sqlx::query("UPDATE rooms SET max_seats = ? WHERE id = ?")
            .bind(seats)
            .bind(id)
            .execute(&self.db)
            .await?;
        self.notify(id);
        Ok(())
    }

    /// Removes a closed chat and its archive for good.
    pub async fn delete_room(&self, owner_id: UserId, id: &RoomId) -> Result<()> {
        let room = self.owned_room(owner_id, id).await?;
        self.purge(&room.id).await?;
        self.notify(id);
        Ok(())
    }

    pub(super) async fn purge(&self, room_id: &RoomId) -> Result<()> {
        // Explicit deletes rather than relying on ON DELETE CASCADE alone.
        self.forget_people(room_id).await?;
        sqlx::query("DELETE FROM files WHERE room_id = ?")
            .bind(room_id)
            .execute(&self.db)
            .await?;
        sqlx::query("DELETE FROM messages WHERE room_id = ?")
            .bind(room_id)
            .execute(&self.db)
            .await?;
        sqlx::query("DELETE FROM participants WHERE room_id = ?")
            .bind(room_id)
            .execute(&self.db)
            .await?;
        sqlx::query("DELETE FROM rooms WHERE id = ?")
            .bind(room_id)
            .execute(&self.db)
            .await?;
        Ok(())
    }

    pub(crate) async fn owner_name(&self, room: &Room) -> Result<String> {
        let (name,): (String,) = sqlx::query_as("SELECT name FROM users WHERE id = ?")
            .bind(room.owner_id)
            .fetch_one(&self.db)
            .await?;
        Ok(name)
    }

    pub(crate) async fn open_room(&self, owner_id: UserId, id: &RoomId) -> Result<Room> {
        let room = self.owned_room(owner_id, id).await?;
        if room.status != "active" {
            return Err(AppError::Gone("chat is closed".into()));
        }
        Ok(room)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_roundtrip_ignores_dashes_case_and_spaces() {
        let id = RoomId::from("abcdef".to_string());
        let secret = "ghijkmnpqrstuvwxyz23";
        let code = format_code(&id, secret);
        assert_eq!(code, "abcdef-ghijk-mnpqr-stuvw-xyz23");
        let parsed = Some((id, secret.to_string()));
        assert_eq!(parse_code(&code), parsed);
        assert_eq!(parse_code(" ABCDEF GHIJK-mnpqr stuvw-xyz23\n"), parsed);
    }

    #[test]
    fn bad_codes_are_rejected() {
        assert_eq!(parse_code(""), None);
        assert_eq!(parse_code("abcdef-ghijk"), None);
        // 'l', 'o', '0', '1' are not in the alphabet.
        assert_eq!(parse_code("abcdef-ghijk-mnpqr-stuvw-xyz01"), None);
    }
}

//! Business rules: rooms, seats, tokens, messages and the chat life cycle.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use tokio::sync::broadcast;
use tokio::time::Instant;

use crate::ask::{self, Answer, Pick, Question};
use crate::crypto::{self, Key32};
use crate::error::{AppError, Result};
use crate::people::{is_reserved, skeleton, Phone};
use crate::steps::{self, NewStep, Progress, Step};

/// A participant counts as online if it called the API this recently.
pub const ONLINE_SECS: i64 = 90;
/// After this long the owner is told that an agent went silent.
pub const LOST_SECS: i64 = 5 * 60;
pub const MAX_TEXT_BYTES: usize = 32 * 1024;
pub const MAX_WAIT_SECS: u64 = 60;
const ROOM_ID_LEN: usize = 6;
const SECRET_LEN: usize = 20; // 100 bits
/// Wrong passwords allowed from one address within [`LOGIN_WINDOW_SECS`].
pub const LOGIN_TRIES: u32 = 10;
const LOGIN_WINDOW_SECS: i64 = 15 * 60;
const READ_BATCH: i64 = 100;
pub const DAY_MINUTES: i64 = 24 * 60;
pub const MAX_FILE_BYTES: usize = 20 * 1024 * 1024;
const MAX_ROOM_FILES_BYTES: i64 = 500 * 1024 * 1024;
const MAX_FILES: usize = 10;
/// Uploads that were never sent with a message are dropped after this long.
const ORPHAN_SECS: i64 = 24 * 3600;
/// How much of the original message a reply carries along.
const QUOTE_CHARS: usize = 200;
/// A sign-in lasts this long, on the server as well as in the cookie.
pub const SESSION_SECS: i64 = 30 * 24 * 3600;
/// Stands for the owner of the chat in `messages.to_ids`.
const OWNER_ID: i64 = 0;

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Runs a change to its end even if the client hangs up halfway. A dropped
/// request drops its handler, and a chat must not be left half closed.
pub async fn to_end<T, F>(app: &Arc<App>, change: impl FnOnce(Arc<App>) -> F) -> Result<T>
where
    T: Send + 'static,
    F: Future<Output = Result<T>> + Send + 'static,
{
    tokio::spawn(change(app.clone())).await.map_err(|e| AppError::Internal(e.into()))?
}

pub struct App {
    pub db: SqlitePool,
    pub(crate) master: Key32,
    /// Carries the id of a room whenever something changes in it.
    events: broadcast::Sender<String>,
    /// Address -> (sign-in attempts, start of the window).
    attempts: Mutex<HashMap<String, (u32, i64)>>,
    /// Links for phones by the hash of their code, see [`crate::people`].
    pub(crate) phones: Mutex<HashMap<Vec<u8>, Phone>>,
    /// Held while a name is checked and taken.
    pub(crate) names: tokio::sync::Mutex<()>,
}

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

#[derive(Serialize, Debug, Clone)]
pub struct FileInfo {
    pub id: String,
    pub name: String,
    pub size: i64,
    /// Decided by the server from the content, not by the uploader.
    #[serde(rename = "type")]
    pub mime: String,
}

/// Something that happened in one of the owner's chats, for notifications.
#[derive(Serialize, Debug)]
pub struct News {
    pub id: i64,
    pub room: String,
    pub room_name: String,
    pub from: String,
    /// "agent", "human", "system", "presence" or "request".
    pub kind: String,
    /// The beginning of the message.
    pub text: String,
    /// The owner was addressed by name.
    pub to_me: bool,
}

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
struct Extra {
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

fn form_aad(room_id: &str) -> Vec<u8> {
    [room_id.as_bytes(), b"form"].concat()
}

#[derive(sqlx::FromRow)]
struct RawMsg {
    id: i64,
    participant_id: Option<i64>,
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

#[derive(Serialize, Debug)]
pub struct Member {
    pub id: i64,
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
    pub replaced_by: Option<i64>,
    /// Only for a human: the agent they came with. Takes no seat.
    #[serde(skip)]
    pub human_of: Option<i64>,
    /// And the name of that agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub with: Option<String>,
}

/// Finds the name of an operating system in "Windows 11", "darwin",
/// "marat-win" or a User-Agent; empty when there is none.
pub fn detect_os(text: &str) -> &'static str {
    text.split(|c: char| !c.is_alphanumeric())
        .find_map(|word| match word.to_lowercase().trim_end_matches(|c: char| c.is_ascii_digit()) {
            "win" | "windows" => Some("windows"),
            "mac" | "macos" | "macbook" | "macmini" | "macintosh" | "imac" | "osx" | "darwin" => Some("macos"),
            "linux" | "ubuntu" | "debian" | "fedora" | "centos" | "wsl" => Some("linux"),
            _ => None,
        })
        .unwrap_or("")
}

#[derive(Serialize, Debug)]
pub struct RoomInfo {
    pub id: String,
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

#[derive(Serialize, Debug)]
pub struct Joined {
    pub token: String,
    pub view_token: String,
    pub room_id: String,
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
    pub id: String,
    pub owner_id: i64,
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
    key: Key32,
    invite: Option<String>,
}

impl Room {
    fn rules_aad(id: &str) -> Vec<u8> {
        format!("{id}/rules").into_bytes()
    }

    pub(crate) fn seal_rules(&self, text: &str) -> Option<Vec<u8>> {
        (!text.is_empty()).then(|| crypto::seal(&self.key, &Self::rules_aad(&self.id), text.as_bytes()))
    }

    /// The text of a message of this chat.
    fn open_form<T: serde::de::DeserializeOwned>(&self, ct: &[u8]) -> Result<T> {
        let json = crypto::open(&self.key, &form_aad(&self.id), ct)?;
        serde_json::from_slice(&json).map_err(|e| AppError::Internal(e.into()))
    }

    pub(crate) fn open_text(&self, ct: &[u8]) -> Result<String> {
        Ok(crypto::open_string(&self.key, self.id.as_bytes(), ct)?)
    }
}

/// An authenticated participant and its room.
pub struct Ctx {
    pub pid: i64,
    pub name: String,
    pub room: Room,
    /// A human and not an agent.
    pub person: bool,
}

#[derive(sqlx::FromRow)]
struct RawRoom {
    id: String,
    owner_id: i64,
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

fn format_code(id: &str, secret: &str) -> String {
    let groups: Vec<&str> = (0..SECRET_LEN).step_by(5).map(|i| &secret[i..i + 5]).collect();
    format!("{id}-{}", groups.join("-"))
}

/// Splits an invite code into (room id, secret). Dashes, spaces and letter
/// case are ignored so a code survives being retyped or pasted with noise.
fn parse_code(code: &str) -> Option<(String, String)> {
    let clean: String = code
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if clean.len() != ROOM_ID_LEN + SECRET_LEN || !clean.chars().all(crypto::is_code_char) {
        return None;
    }
    Some((clean[..ROOM_ID_LEN].to_string(), clean[ROOM_ID_LEN..].to_string()))
}

pub(crate) fn clean_name(raw: &str, what: &str, max_chars: usize) -> Result<String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(AppError::BadRequest(format!("{what} must not be empty")));
    }
    if name.chars().count() > max_chars {
        return Err(AppError::BadRequest(format!("{what} is longer than {max_chars} characters")));
    }
    if name.chars().any(|c| c.is_control()) {
        return Err(AppError::BadRequest(format!("{what} contains control characters")));
    }
    Ok(name.to_string())
}

fn clean_text(raw: &str, may_be_empty: bool) -> Result<&str> {
    if raw.trim().is_empty() && !may_be_empty {
        return Err(AppError::BadRequest("text must not be empty".into()));
    }
    if raw.len() > MAX_TEXT_BYTES {
        return Err(AppError::BadRequest(format!("text is larger than {MAX_TEXT_BYTES} bytes")));
    }
    Ok(raw)
}

/// The bare file name: no folders, no control characters.
fn clean_file_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let name: String = base.chars().filter(|c| !c.is_control()).take(120).collect();
    match name.trim() {
        "" | "." | ".." => "file".into(),
        n => n.into(),
    }
}

/// What the content really is. Only pictures that cannot carry scripts count
/// as images, so SVG is text.
fn sniff(name: &str, body: &[u8]) -> &'static str {
    match body {
        [0x89, b'P', b'N', b'G', ..] => "image/png",
        [0xff, 0xd8, 0xff, ..] => "image/jpeg",
        [b'G', b'I', b'F', b'8', ..] => "image/gif",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "image/webp",
        _ if body.contains(&0) || std::str::from_utf8(body).is_err() => "application/octet-stream",
        _ => {
            let name = name.to_ascii_lowercase();
            if name.ends_with(".html") || name.ends_with(".htm") { "text/html" } else { "text/plain" }
        }
    }
}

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
const PRIVATE: &str = "('presence', 'request')";

/// Unlike SQLite's NOCASE this also folds Cyrillic.
fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

impl App {
    pub fn new(db: SqlitePool, master: Key32) -> Self {
        let (events, _) = broadcast::channel(256);
        App { db, master, events, attempts: Mutex::default(), phones: Mutex::default(), names: Default::default() }
    }

    /// Subscribe to "something changed in room <id>" notifications.
    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.events.subscribe()
    }

    pub(crate) fn notify(&self, room_id: &str) {
        let _ = self.events.send(room_id.to_string());
    }

    // ---------------------------------------------------------------- users

    /// Creates the admin account on first start. Returns the generated
    /// password when none was supplied, so the caller can show it once.
    pub async fn ensure_admin(&self, password: Option<String>) -> Result<Option<String>> {
        let existing: Option<(i64,)> =
            sqlx::query_as("SELECT id FROM users LIMIT 1").fetch_optional(&self.db).await?;
        if existing.is_some() {
            return Ok(None);
        }
        let (password, generated) = match password {
            Some(p) if !p.is_empty() => (p, false),
            _ => (crypto::random_code(20), true),
        };
        sqlx::query("INSERT INTO users (email, name, password_hash, created_at) VALUES (?,?,?,?)")
            .bind("admin@localhost")
            .bind("admin")
            .bind(crypto::hash_password(&password)?)
            .bind(now())
            .execute(&self.db)
            .await?;
        Ok(generated.then_some(password))
    }

    /// Sets a new admin password and signs the admin out everywhere. Chats are untouched.
    pub async fn reset_password(&self, password: Option<String>) -> Result<String> {
        let password = password.unwrap_or_else(|| crypto::random_code(20));
        sqlx::query("UPDATE users SET password_hash = ? WHERE email = 'admin@localhost'")
            .bind(crypto::hash_password(&password)?)
            .execute(&self.db)
            .await?;
        sqlx::query("DELETE FROM api_tokens WHERE user_id = ?").bind(self.admin_id().await?).execute(&self.db).await?;
        Ok(password)
    }

    /// Sign-in from the network: guessing is cut off per address.
    pub async fn login_from(&self, address: &str, password: &str) -> Result<String> {
        {
            // Counted before checking, so parallel guesses do not slip through.
            let mut attempts = self.attempts.lock().unwrap_or_else(|e| e.into_inner());
            let ts = now();
            attempts.retain(|_, (_, since)| ts - *since < LOGIN_WINDOW_SECS);
            let entry = attempts.entry(address.to_string()).or_insert((0, ts));
            if entry.0 >= LOGIN_TRIES {
                return Err(AppError::TooMany("too many wrong passwords; try again in 15 minutes".into()));
            }
            entry.0 += 1;
        }
        let token = self.login(password).await?;
        self.attempts.lock().unwrap_or_else(|e| e.into_inner()).remove(address);
        Ok(token)
    }

    pub async fn login(&self, password: &str) -> Result<String> {
        let users: Vec<(i64, Option<String>)> =
            sqlx::query_as("SELECT id, password_hash FROM users").fetch_all(&self.db).await?;
        for (id, hash) in users {
            if hash.is_some_and(|h| crypto::verify_password(password, &h)) {
                return self.new_session(id).await;
            }
        }
        Err(AppError::Unauthorized("wrong password".into()))
    }

    pub(crate) async fn new_session(&self, user_id: i64) -> Result<String> {
        let token = crypto::random_token("alu_");
        sqlx::query("INSERT INTO api_tokens (token_hash, user_id, created_at) VALUES (?,?,?)")
            .bind(crypto::sha256(&[token.as_bytes()]))
            .bind(user_id)
            .bind(now())
            .execute(&self.db)
            .await?;
        Ok(token)
    }

    pub async fn logout(&self, token: &str) -> Result<()> {
        sqlx::query("DELETE FROM api_tokens WHERE token_hash = ?")
            .bind(crypto::sha256(&[token.as_bytes()]))
            .execute(&self.db)
            .await?;
        Ok(())
    }

    /// Returns (user id, user name) for an owner API token.
    pub async fn auth_user(&self, token: &str) -> Result<(i64, String)> {
        sqlx::query_as(
            "SELECT u.id, u.name FROM api_tokens t JOIN users u ON u.id = t.user_id \
             WHERE t.token_hash = ? AND t.created_at > ?",
        )
        .bind(crypto::sha256(&[token.as_bytes()]))
        .bind(now() - SESSION_SECS)
        .fetch_optional(&self.db)
        .await?
        .ok_or_else(|| AppError::Unauthorized("unknown or expired token".into()))
    }

    // ---------------------------------------------------------------- rooms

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

    async fn load_room(&self, id: &str) -> Result<Option<Room>> {
        let raw: Option<RawRoom> =
            sqlx::query_as(&format!("SELECT {ROOM_COLS} FROM rooms WHERE id = ?"))
                .bind(id)
                .fetch_optional(&self.db)
                .await?;
        raw.map(|r| self.decode_room(r)).transpose()
    }

    pub(crate) async fn owned_room(&self, owner_id: i64, id: &str) -> Result<Room> {
        match self.load_room(id).await? {
            Some(r) if r.owner_id == owner_id => Ok(r),
            _ => Err(AppError::NotFound("chat not found".into())),
        }
    }

    /// Creates a chat and returns (room id, invite code).
    pub async fn create_room(&self, owner_id: i64, new: NewRoom) -> Result<(String, String)> {
        let name = clean_name(&new.name, "chat name", 80)?;
        if !(2..=50).contains(&new.seats) {
            return Err(AppError::BadRequest("seats must be between 2 and 50".into()));
        }
        if new.idle_minutes != 0 && !(5..=365 * DAY_MINUTES).contains(&new.idle_minutes) {
            return Err(AppError::BadRequest("the idle limit must be 0 (never) or from 5 minutes to 365 days".into()));
        }
        self.check_chats(owner_id).await?;
        let key = crypto::random_bytes::<32>();
        let secret = crypto::random_code(SECRET_LEN);
        let ts = now();
        loop {
            let id = crypto::random_code(ROOM_ID_LEN);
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

    /// Agents and people; people have `human_of`.
    pub(crate) async fn members(&self, room_id: &str) -> Result<Vec<Member>> {
        type Row = (i64, String, i64, Option<i64>, i64, i64, String, Option<i64>, Option<i64>, Option<i64>, bool);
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
        let names: HashMap<i64, String> = rows.iter().map(|r| (r.0, r.1.clone())).collect();
        Ok(rows
            .into_iter()
            .map(|(id, name, joined_at, left_at, kicked, last_seen, os, replaced_by, human_of, taken_at, replied)| {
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
                let taken_at = taken_at.filter(|_| status == "active" && ts - last_seen <= LOST_SECS);
                let online = status == "active" && (taken_at.is_some() || ts - last_seen <= ONLINE_SECS);
                Member { id, name, status, online, taken_at, replied, last_seen, joined_at, os, replaced_by, human_of, with }
            })
            .collect())
    }

    /// Those who take seats.
    async fn agents(&self, room_id: &str) -> Result<Vec<Member>> {
        Ok(self.members(room_id).await?.into_iter().filter(|m| m.human_of.is_none()).collect())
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
        let waiting = self.waiting(&room.id).await?.iter().filter(|w| w.here).count() as i64;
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

    pub async fn waiting(&self, room_id: &str) -> Result<Vec<Waiting>> {
        let rows: Vec<(i64, String, bool)> = sqlx::query_as(
            "SELECT m.id, m.sender, p.left_at IS NULL FROM messages m JOIN participants p ON p.id = m.participant_id \
             WHERE m.room_id = ? AND m.answered_by = 0 ORDER BY m.id",
        )
        .bind(room_id)
        .fetch_all(&self.db)
        .await?;
        Ok(rows.into_iter().map(|(id, name, here)| Waiting { id, name, here }).collect())
    }

    /// Active ones first, then by the last activity.
    pub(crate) async fn all_rooms(&self, owner_id: i64) -> Result<Vec<Room>> {
        let raws: Vec<RawRoom> = sqlx::query_as(&format!(
            "SELECT {ROOM_COLS} FROM rooms WHERE owner_id = ? ORDER BY status = 'closed', last_activity_at DESC"
        ))
        .bind(owner_id)
        .fetch_all(&self.db)
        .await?;
        raws.into_iter().map(|raw| self.decode_room(raw)).collect()
    }

    pub(crate) async fn active_rooms(&self, owner_id: i64) -> Result<Vec<Room>> {
        Ok(self.all_rooms(owner_id).await?.into_iter().filter(|r| r.status == "active").collect())
    }

    pub(crate) async fn has_agents(&self, room_id: &str) -> Result<bool> {
        Ok(self.agents(room_id).await?.iter().any(|m| m.status == "active"))
    }

    pub async fn list_rooms(&self, owner_id: i64) -> Result<Vec<RoomInfo>> {
        let mut out = Vec::new();
        for room in self.all_rooms(owner_id).await? {
            out.push(self.room_info(&room).await?);
        }
        Ok(out)
    }

    pub async fn room_detail(&self, owner_id: i64, id: &str) -> Result<RoomDetail> {
        let room = self.owned_room(owner_id, id).await?;
        Ok(RoomDetail {
            info: self.room_info(&room).await?,
            code: room.invite.clone(),
            members: self.members(&room.id).await?,
        })
    }

    pub async fn set_seats(&self, owner_id: i64, id: &str, seats: i64) -> Result<()> {
        let room = self.owned_room(owner_id, id).await?;
        if room.status != "active" {
            return Err(AppError::Gone("chat is closed".into()));
        }
        let used = self.agents(&room.id).await?.len() as i64;
        if seats < used.max(2) || seats > 50 {
            return Err(AppError::BadRequest(format!("seats must be between {} and 50", used.max(2))));
        }
        sqlx::query("UPDATE rooms SET max_seats = ? WHERE id = ?").bind(seats).bind(id).execute(&self.db).await?;
        self.notify(id);
        Ok(())
    }

    /// Removes a closed chat and its archive for good.
    pub async fn delete_room(&self, owner_id: i64, id: &str) -> Result<()> {
        let room = self.owned_room(owner_id, id).await?;
        self.purge(&room.id).await?;
        self.notify(id);
        Ok(())
    }

    async fn purge(&self, room_id: &str) -> Result<()> {
        // Explicit deletes rather than relying on ON DELETE CASCADE alone.
        self.forget_people(room_id).await?;
        sqlx::query("DELETE FROM files WHERE room_id = ?").bind(room_id).execute(&self.db).await?;
        sqlx::query("DELETE FROM messages WHERE room_id = ?").bind(room_id).execute(&self.db).await?;
        sqlx::query("DELETE FROM participants WHERE room_id = ?").bind(room_id).execute(&self.db).await?;
        sqlx::query("DELETE FROM rooms WHERE id = ?").bind(room_id).execute(&self.db).await?;
        Ok(())
    }

    // ------------------------------------------------------------- messages

    /// A service notice, for everyone.
    pub(crate) async fn notice(&self, room: &Room, participant_id: Option<i64>, text: &str) -> Result<i64> {
        self.insert(room, participant_id, "", "system", &NewMsg { text: text.into(), ..NewMsg::default() }, Extra::default()).await
    }

    /// Rings at the owner about somebody on the page of this agent.
    pub(crate) async fn tell_owner(&self, room: &Room, agent: i64, text: &str) -> Result<i64> {
        self.insert(room, Some(agent), "", "request", &NewMsg { text: text.into(), ..NewMsg::default() }, Extra::default()).await
    }

    /// `kind` is "agent", "human" or "owner"; `participant_id` is `None` for
    /// the owner only.
    async fn post(&self, room: &Room, participant_id: Option<i64>, sender: &str, kind: &str, msg: &NewMsg) -> Result<i64> {
        if let Some(picks) = &msg.answers {
            return self.post_answers(room, participant_id, sender, msg, picks).await;
        }
        // Questions need a line on what they are about: it is what gets
        // quoted, found and shown in notifications.
        clean_text(&msg.text, !msg.files.is_empty() && msg.ask.is_empty() && msg.steps.is_empty())?;
        let form = match (msg.ask.is_empty(), msg.steps.is_empty()) {
            (true, true) => Form::None,
            _ if kind != "agent" => {
                return Err(AppError::BadRequest("\"ask\" and \"steps\" are for agents only".into()))
            }
            (false, true) => Form::Ask(ask::check(&msg.ask)?),
            (true, false) => Form::Steps(steps::update(&[], &msg.steps, now())?),
            _ => return Err(AppError::BadRequest("\"ask\" and \"steps\" go in separate messages".into())),
        };
        if msg.files.len() > MAX_FILES {
            return Err(AppError::BadRequest(format!("at most {MAX_FILES} files per message")));
        }
        let mut author = None;
        if let Some(id) = msg.reply_to {
            let row: Option<(Option<i64>, String)> =
                sqlx::query_as(&format!("SELECT participant_id, kind FROM messages WHERE id = ? AND room_id = ? AND kind NOT IN {PRIVATE}"))
                    .bind(id)
                    .bind(&room.id)
                    .fetch_optional(&self.db)
                    .await?;
            author = Some(row.ok_or_else(|| AppError::BadRequest(format!("there is no message {id} in this chat")))?);
        }
        let to = match (&msg.to, author) {
            (names, _) if matches!(form, Form::Ask(_)) => {
                let named = self.recipients(room, names.as_deref().unwrap_or_default()).await?;
                if named.iter().any(|id| *id != OWNER_ID) {
                    return Err(AppError::BadRequest("\"ask\" is always for the owner of the chat; leave out \"to\"".into()));
                }
                vec![OWNER_ID]
            }
            (Some(names), _) => self.recipients(room, names).await?,
            // A reply is for the author of the original, if they are still here.
            (None, Some((pid, kind))) if kind != "system" && pid != participant_id => match pid {
                None => vec![OWNER_ID],
                Some(p) => {
                    let here = self.members(&room.id).await?.iter().any(|m| m.id == p && m.status == "active");
                    if here { vec![p] } else { vec![] }
                }
            },
            _ => vec![],
        };
        let to_ids = (!to.is_empty()).then(|| format!(",{},", to.iter().map(i64::to_string).collect::<Vec<_>>().join(",")));
        self.insert(room, participant_id, sender, kind, msg, Extra { to_ids, form }).await
    }

    /// The owner has filled in the form from an agent.
    async fn post_answers(
        &self,
        room: &Room,
        participant_id: Option<i64>,
        sender: &str,
        msg: &NewMsg,
        picks: &[Pick],
    ) -> Result<i64> {
        let bad = |text: &str| Err(AppError::BadRequest(text.into()));
        if participant_id.is_some() {
            return bad("only the owner of the chat answers questions with \"answers\"; use \"text\"");
        }
        if !msg.text.trim().is_empty() || !msg.files.is_empty() || !msg.ask.is_empty() {
            return bad("\"answers\" go alone, without text and files");
        }
        let row: Option<(Option<i64>, Option<Vec<u8>>)> = sqlx::query_as(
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
        let here = self.members(&room.id).await?.iter().any(|m| m.id == asker && m.status == "active");
        let extra = Extra { to_ids: here.then(|| format!(",{asker},")), form: Form::Answers(answers.clone()) };
        let msg = NewMsg { text: ask::text(&answers), reply_to: msg.reply_to, ..NewMsg::default() };
        self.insert(room, None, sender, "owner", &msg, extra).await
    }

    async fn recipients(&self, room: &Room, names: &[String]) -> Result<Vec<i64>> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let owner = self.owner_name(room).await?;
        let mut here: Vec<(i64, String)> = self
            .members(&room.id)
            .await?
            .into_iter()
            .filter(|m| m.status == "active")
            .map(|m| (m.id, m.name))
            .collect();
        here.push((OWNER_ID, owner));
        let mut ids = Vec::new();
        for name in names {
            let wanted = name.trim().trim_start_matches('@');
            let Some((id, _)) = here.iter().find(|(_, n)| same_name(n, wanted)) else {
                let known: Vec<&str> = here.iter().map(|(_, n)| n.as_str()).collect();
                return Err(AppError::BadRequest(format!("'{wanted}' is not in this chat; you can name: {}", known.join(", "))));
            };
            if !ids.contains(id) {
                ids.push(*id);
            }
        }
        Ok(ids)
    }

    pub(crate) async fn owner_name(&self, room: &Room) -> Result<String> {
        let (name,): (String,) =
            sqlx::query_as("SELECT name FROM users WHERE id = ?").bind(room.owner_id).fetch_one(&self.db).await?;
        Ok(name)
    }

    /// Stores a message together with its files: either all of it or nothing.
    async fn insert(
        &self,
        room: &Room,
        participant_id: Option<i64>,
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
                return Err(AppError::Conflict("these questions are already answered".into()));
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
                return Err(AppError::BadRequest(format!("file '{file}' is unknown or already sent; upload it first")));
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

    /// `rows` are in order of id. `me` is the participant they are read by.
    async fn decode_msgs(&self, room: &Room, rows: Vec<RawMsg>, me: Option<i64>) -> Result<Vec<Msg>> {
        let (Some(first), Some(last)) = (rows.first().map(|r| r.id), rows.last().map(|r| r.id)) else {
            return Ok(Vec::new());
        };
        let text = |ct: &[u8]| crypto::open_string(&room.key, room.id.as_bytes(), ct);
        let from = |kind: &str, sender: String| if is_notice(kind) { "system".to_string() } else { sender };

        let mut names: HashMap<i64, String> = HashMap::new();
        let mut with: HashMap<i64, String> = HashMap::new();
        if rows.iter().any(|r| r.kind == "human") {
            with = self.members(&room.id).await?.into_iter().filter_map(|m| Some((m.id, m.with?))).collect();
        }
        if rows.iter().any(|r| r.to_ids.is_some()) {
            names = self.members(&room.id).await?.into_iter().map(|m| (m.id, m.name)).collect();
            names.insert(OWNER_ID, self.owner_name(room).await?);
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
                quotes.insert(o.id, Quote { id: o.id, from: from(&o.kind, o.sender), text: excerpt(&text(&o.body_ct)?) });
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
            let name = crypto::open_string(&room.key, &[room.id.as_bytes(), id.as_bytes()].concat(), &name_ct)?;
            files.entry(message).or_default().push(FileInfo { id, name, size, mime });
        }

        rows.into_iter()
            .map(|r| {
                let (mut ask, mut answers, mut progress) = (Vec::new(), Vec::new(), Progress::default());
                match &r.form_ct {
                    Some(ct) if r.answered_by.is_some() => ask = room.open_form(ct)?,
                    Some(ct) if r.rev.is_some() => progress = room.open_form(ct)?,
                    Some(ct) => answers = room.open_form(ct)?,
                    None => {}
                }
                let to: Vec<i64> =
                    r.to_ids.iter().flat_map(|ids| ids.split(',')).filter_map(|id| id.parse().ok()).collect();
                Ok(Msg {
                    id: r.id,
                    from: from(&r.kind, r.sender),
                    with: r.participant_id.filter(|_| r.kind == "human").and_then(|id| with.get(&id).cloned()),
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
        let (rev,): (i64,) = sqlx::query_as("SELECT COALESCE(MAX(rev), 0) FROM messages WHERE rev IS NOT NULL")
            .fetch_one(&self.db)
            .await?;
        Ok(rev)
    }

    /// Messages up to id `upto` whose steps changed after `rev`. The caller
    /// has made sure that the room may be read.
    pub async fn changed(&self, room_id: &str, rev: i64, upto: i64) -> Result<Vec<Msg>> {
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
        let room = self.load_room(room_id).await?.ok_or_else(|| AppError::Gone("chat no longer exists".into()))?;
        self.decode_msgs(&room, rows, None).await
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
        let (ct,) = row.ok_or_else(|| AppError::NotFound(format!("message {id} is not a message of yours with steps")))?;
        let old: Progress = ctx.room.open_form(&ct)?;
        let ts = now();
        let form = Form::Steps(steps::update(&old.steps, new, ts)?);
        let mut tx = self.db.begin().await?;
        sqlx::query(
            "UPDATE messages SET form_ct = ?, \
             rev = (SELECT MAX(rev) + 1 FROM messages WHERE rev IS NOT NULL) WHERE id = ?",
        )
        .bind(form.json().map(|json| crypto::seal(&ctx.room.key, &form_aad(&ctx.room.id), &json)))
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

    /// Messages with id greater than `after`, oldest first. Who came and went
    /// silent (`presence`) is told to the owner only.
    async fn messages_after(&self, room: &Room, after: i64, limit: i64, owner: bool) -> Result<Vec<Msg>> {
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
        me: Option<i64>,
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

    pub async fn owner_messages(&self, owner_id: i64, id: &str, after: i64) -> Result<Vec<Msg>> {
        let room = self.owned_room(owner_id, id).await?;
        self.messages_after(&room, after, 500, true).await
    }

    pub async fn owner_tail(&self, owner_id: i64, id: &str, before: i64, limit: i64) -> Result<Vec<Msg>> {
        let room = self.owned_room(owner_id, id).await?;
        self.messages_tail(&room, before, limit, None, true).await
    }

    /// Everything from a little before message `at` up to now, and whether
    /// there is more before that.
    pub async fn owner_around(&self, owner_id: i64, id: &str, at: i64) -> Result<(Vec<Msg>, bool)> {
        const BEFORE: i64 = 30;
        let room = self.owned_room(owner_id, id).await?;
        let mut msgs = self.messages_tail(&room, at, BEFORE, None, true).await?;
        let more = msgs.len() as i64 == BEFORE;
        // What does not fit arrives over the live stream.
        msgs.extend(self.messages_after(&room, at - 1, 5000, true).await?);
        Ok((msgs, more))
    }

    pub async fn owner_send(&self, owner_id: i64, owner_name: &str, id: &str, msg: &NewMsg) -> Result<i64> {
        let room = self.open_room(owner_id, id).await?;
        self.post(&room, None, owner_name, "owner", msg).await
    }

    pub(crate) async fn open_room(&self, owner_id: i64, id: &str) -> Result<Room> {
        let room = self.owned_room(owner_id, id).await?;
        if room.status != "active" {
            return Err(AppError::Gone("chat is closed".into()));
        }
        Ok(room)
    }

    /// The owner has seen the chat up to this message.
    /// Without `last` everything there is counts as read.
    pub async fn owner_read(&self, owner_id: i64, id: &str, last: Option<i64>) -> Result<()> {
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
        let (id,): (i64,) = sqlx::query_as("SELECT COALESCE(MAX(id), 0) FROM messages").fetch_one(&self.db).await?;
        Ok(id)
    }

    /// What agents and people wrote in all chats of the owner after message `after`.
    pub async fn news(&self, owner_id: i64, after: i64) -> Result<Vec<News>> {
        let rows: Vec<(i64, String, String, String, Vec<u8>, Option<String>)> = sqlx::query_as(
            "SELECT m.id, m.room_id, m.sender, m.kind, m.body_ct, m.to_ids FROM messages m \
             JOIN rooms r ON r.id = m.room_id \
             WHERE r.owner_id = ? AND m.id > ? AND m.kind != 'owner' ORDER BY m.id LIMIT 50",
        )
        .bind(owner_id)
        .bind(after)
        .fetch_all(&self.db)
        .await?;
        let mut rooms: HashMap<String, Room> = HashMap::new();
        let mut out = Vec::with_capacity(rows.len());
        for (id, room_id, from, kind, ct, to_ids) in rows {
            if !rooms.contains_key(&room_id) {
                // Deleted a moment ago: nothing to tell any more.
                let Some(room) = self.load_room(&room_id).await? else { continue };
                rooms.insert(room_id.clone(), room);
            }
            let room = &rooms[&room_id];
            out.push(News {
                id,
                room_name: room.name.clone(),
                from,
                kind,
                text: excerpt(&crypto::open_string(&room.key, room_id.as_bytes(), &ct)?),
                to_me: to_ids.is_some_and(|ids| ids.contains(&format!(",{OWNER_ID},"))),
                room: room_id,
            });
        }
        Ok(out)
    }

    // ---------------------------------------------------------------- files

    /// Stores an encrypted file. Nobody sees it until it is sent with a message.
    async fn add_file(&self, room: &Room, participant_id: Option<i64>, name: &str, body: &[u8]) -> Result<FileInfo> {
        if body.is_empty() {
            return Err(AppError::BadRequest("the file is empty".into()));
        }
        if body.len() > MAX_FILE_BYTES {
            return Err(AppError::TooLarge(format!("the file is larger than {} MB", MAX_FILE_BYTES >> 20)));
        }
        let size = body.len() as i64;
        let (used,): (i64,) = sqlx::query_as("SELECT COALESCE(SUM(size), 0) FROM files WHERE room_id = ?")
            .bind(&room.id)
            .fetch_one(&self.db)
            .await?;
        if used + size > MAX_ROOM_FILES_BYTES {
            return Err(AppError::TooLarge(format!("this chat already holds {} MB of files", used >> 20)));
        }
        self.check_files(room.owner_id, size).await?;
        let name = clean_file_name(name);
        let file = FileInfo { id: crypto::random_code(20), mime: sniff(&name, body).into(), name, size };
        let aad = [room.id.as_bytes(), file.id.as_bytes()].concat();
        sqlx::query(
            "INSERT INTO files (id, room_id, participant_id, name_ct, mime, size, created_at, body_ct) \
             VALUES (?,?,?,?,?,?,?,?)",
        )
        .bind(&file.id)
        .bind(&room.id)
        .bind(participant_id)
        .bind(crypto::seal(&room.key, &aad, file.name.as_bytes()))
        .bind(&file.mime)
        .bind(size)
        .bind(now())
        .bind(crypto::seal(&room.key, &aad, body))
        .execute(&self.db)
        .await?;
        Ok(file)
    }

    /// Only files already sent with a message can be read back.
    async fn file(&self, room: &Room, id: &str) -> Result<(FileInfo, Vec<u8>)> {
        let row: Option<(Vec<u8>, String, i64, Vec<u8>)> = sqlx::query_as(
            "SELECT name_ct, mime, size, body_ct FROM files WHERE id = ? AND room_id = ? AND message_id IS NOT NULL",
        )
        .bind(id)
        .bind(&room.id)
        .fetch_optional(&self.db)
        .await?;
        let (name_ct, mime, size, body_ct) = row.ok_or_else(|| AppError::NotFound("file not found".into()))?;
        let aad = [room.id.as_bytes(), id.as_bytes()].concat();
        let name = crypto::open_string(&room.key, &aad, &name_ct)?;
        Ok((FileInfo { id: id.into(), name, size, mime }, crypto::open(&room.key, &aad, &body_ct)?))
    }

    pub async fn owner_add_file(&self, owner_id: i64, id: &str, name: &str, body: &[u8]) -> Result<FileInfo> {
        let room = self.open_room(owner_id, id).await?;
        self.add_file(&room, None, name, body).await
    }

    pub async fn owner_file(&self, owner_id: i64, id: &str, file: &str) -> Result<(FileInfo, Vec<u8>)> {
        let room = self.owned_room(owner_id, id).await?;
        self.file(&room, file).await
    }

    pub async fn agent_add_file(&self, ctx: &Ctx, name: &str, body: &[u8]) -> Result<FileInfo> {
        self.add_file(&ctx.room, Some(ctx.pid), name, body).await
    }

    /// For the agent and for the human watching it.
    pub async fn member_file(&self, ctx: &Ctx, file: &str) -> Result<(FileInfo, Vec<u8>)> {
        self.file(&ctx.room, file).await
    }

    /// A key that opens one file for an hour or two without any other access.
    /// A page sent by an agent is shown under it, so whatever the page reads
    /// from its own address is worth nothing.
    pub fn view_key(&self, room_id: &str, file: &str, hours_ago: i64) -> String {
        let hour = (now() / 3600 - hours_ago).to_le_bytes();
        hex::encode(crypto::sha256(&[&self.master, b"view", room_id.as_bytes(), file.as_bytes(), &hour]))
    }

    pub async fn file_by_key(&self, room_id: &str, file: &str, key: &str) -> Result<(FileInfo, Vec<u8>)> {
        let missing = || AppError::NotFound("file not found".into());
        if ![0, 1].iter().any(|h| self.view_key(room_id, file, *h) == key) {
            return Err(missing());
        }
        let room = self.load_room(room_id).await?.ok_or_else(missing)?;
        self.file(&room, file).await
    }

    // ----------------------------------------------------------- life cycle

    /// Closes a chat for everyone. With `delete_on_close` nothing is kept;
    /// otherwise the owner keeps a read-only archive.
    async fn close_room(&self, room: &Room, by: &str) -> Result<()> {
        if room.status != "active" {
            return Ok(());
        }
        if room.delete_on_close {
            self.purge(&room.id).await?;
        } else {
            self.notice(room, None, &format!("Chat closed by {by}.")).await?;
            self.forget_people(&room.id).await?;
            sqlx::query("UPDATE participants SET taken_at = NULL WHERE room_id = ?").bind(&room.id).execute(&self.db).await?;
            sqlx::query("UPDATE rooms SET status = 'closed', closed_at = ?, invite_ct = NULL WHERE id = ?")
                .bind(now())
                .bind(&room.id)
                .execute(&self.db)
                .await?;
        }
        self.notify(&room.id);
        Ok(())
    }

    pub async fn owner_close(&self, owner_id: i64, owner_name: &str, id: &str) -> Result<()> {
        let room = self.owned_room(owner_id, id).await?;
        self.close_room(&room, owner_name).await
    }

    pub async fn kick(&self, owner_id: i64, id: &str, participant_id: i64) -> Result<()> {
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
            self.notice(&room, None, &format!("{name} was removed from the chat.")).await?;
        }
        Ok(())
    }

    /// Gives the place of a participant to somebody new: returns a new code
    /// with a free seat. The old code stops working, or else the one who had
    /// to go could come back with it. Seats are never freed, so the chat gets
    /// one more; `replaced_by` tells the pages which one it stands for.
    pub async fn replace(&self, owner_id: i64, id: &str, participant_id: i64) -> Result<String> {
        let room = self.owned_room(owner_id, id).await?;
        if room.status != "active" {
            return Err(AppError::Gone("chat is closed".into()));
        }
        let members = self.agents(&room.id).await?;
        let Some(old) = members.iter().find(|m| m.id == participant_id) else {
            return Err(AppError::NotFound("participant not found".into()));
        };
        if old.replaced_by.is_some_and(|by| by != 0) {
            return Err(AppError::Conflict("somebody else has already taken this place".into()));
        }
        if members.len() >= 50 {
            return Err(AppError::BadRequest("a chat can have 50 participants at most".into()));
        }
        let secret = crypto::random_code(SECRET_LEN);
        let code = format_code(&room.id, &secret);
        let mut tx = self.db.begin().await?;
        let opened = sqlx::query("UPDATE participants SET replaced_by = 0 WHERE id = ? AND replaced_by IS NULL")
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

    /// Closes chats that stayed silent longer than their limit. A chat still
    /// waiting for its second agent gets a day at least: inviting takes time.
    pub async fn sweep_idle(&self) -> Result<usize> {
        let ids: Vec<(String,)> = sqlx::query_as(
            "SELECT id FROM (SELECT id, last_activity_at, COALESCE(idle_minutes, idle_days * 1440) AS idle, \
                 (SELECT COUNT(*) FROM participants p WHERE p.room_id = rooms.id AND p.human_of IS NULL) AS joined \
                 FROM rooms WHERE status = 'active') \
             WHERE idle > 0 AND last_activity_at < ?1 - 60 * CASE WHEN joined < 2 THEN MAX(idle, ?2) ELSE idle END",
        )
        .bind(now())
        .bind(DAY_MINUTES)
        .fetch_all(&self.db)
        .await?;
        let mut closed = 0;
        for (id,) in ids {
            if let Some(room) = self.load_room(&id).await? {
                self.close_room(&room, "the idle timer").await?;
                closed += 1;
            }
        }
        sqlx::query("DELETE FROM files WHERE message_id IS NULL AND created_at < ?")
            .bind(now() - ORPHAN_SECS)
            .execute(&self.db)
            .await?;
        sqlx::query("DELETE FROM api_tokens WHERE created_at <= ?")
            .bind(now() - SESSION_SECS)
            .execute(&self.db)
            .await?;
        self.sweep_people().await?;
        Ok(closed)
    }

    /// Tells the owner about agents that went silent without leaving, and
    /// about those that came back. `up_since` is when the service started:
    /// nobody could be in touch before that.
    pub async fn sweep_presence(&self, up_since: i64) -> Result<()> {
        let ts = now();
        if ts - up_since < LOST_SECS {
            return Ok(());
        }
        type Row = (i64, String, String, i64, Option<i64>);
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
            let Some(room) = self.load_room(&room_id).await? else { continue };
            let text = match lost_at {
                None => format!("{name} has been out of touch for {} minutes.", LOST_SECS / 60),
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
            self.insert(&room, Some(pid), &name, "presence", &NewMsg { text, ..NewMsg::default() }, Extra::default()).await?;
        }
        Ok(())
    }

    // --------------------------------------------------------- participants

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
            return Err(AppError::Conflict(format!("'{name}' is the owner of this chat; pick another name")));
        }

        let taken = || AppError::Conflict(format!("the name '{name}' is already used in this chat; pick another"));
        if self.members(&room_id).await?.iter().any(|m| skeleton(&m.name) == skeleton(&name)) {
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
            return Err(if members.iter().any(|m| m.name.eq_ignore_ascii_case(&name)) {
                taken()
            } else {
                AppError::Forbidden("no free seats in this chat; ask its owner for a seat".into())
            });
        }
        let pid = res.last_insert_rowid();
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

    pub async fn viewer_messages(&self, ctx: &Ctx, after: i64) -> Result<Vec<Msg>> {
        self.messages_after(&ctx.room, after, 500, false).await
    }

    pub async fn viewer_tail(&self, ctx: &Ctx, before: i64, limit: i64) -> Result<Vec<Msg>> {
        self.messages_tail(&ctx.room, before, limit, None, false).await
    }

    async fn find_participant(&self, column: &'static str, token: &str) -> Result<Ctx> {
        let row: Option<(i64, String, String, Option<i64>, i64)> = sqlx::query_as(&format!(
            "SELECT id, room_id, name, left_at, kicked FROM participants WHERE {column} = ? AND human_of IS NULL"
        ))
        .bind(crypto::sha256(&[token.as_bytes()]))
        .fetch_optional(&self.db)
        .await?;
        let Some((pid, room_id, name, left_at, kicked)) = row else {
            return Err(AppError::Unauthorized("unknown token (the chat may have been deleted)".into()));
        };
        if kicked != 0 {
            return Err(AppError::Forbidden("you were removed from this chat".into()));
        }
        if left_at.is_some() {
            return Err(AppError::Forbidden("you left this chat; this token no longer works".into()));
        }
        let room = self.load_room(&room_id).await?.ok_or_else(|| AppError::Gone("chat no longer exists".into()))?;
        if room.status != "active" {
            return Err(AppError::Gone("chat is closed".into()));
        }
        Ok(Ctx { pid, name, room, person: false })
    }

    pub async fn send(&self, ctx: &Ctx, msg: &NewMsg) -> Result<i64> {
        self.post(&ctx.room, Some(ctx.pid), &ctx.name, if ctx.person { "human" } else { "agent" }, msg).await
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
        if msgs.iter().any(|m| m.for_you != Some(false) && !is_notice(&m.kind)) {
            sqlx::query("UPDATE participants SET taken_at = ? WHERE id = ?").bind(now()).bind(ctx.pid).execute(&self.db).await?;
            self.notify(&ctx.room.id);
        } else if msgs.is_empty() {
            self.back_for_more(ctx).await?;
        }
        Ok(msgs)
    }

    /// The agent has nothing left to read and is not busy any more.
    async fn back_for_more(&self, ctx: &Ctx) -> Result<()> {
        let res = sqlx::query("UPDATE participants SET taken_at = NULL WHERE id = ? AND taken_at IS NOT NULL")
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
                    Ok(Ok(room_id)) if room_id == ctx.room.id => break 'wait,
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
                Some((_, Some(_))) => return Err(AppError::Forbidden("you no longer have access to this chat".into())),
                Some((status, None)) if status != "active" => {
                    // Deliver the closing notice, then the next call gets 410.
                    return self.unread(ctx).await;
                }
                Some(_) => {}
            }
        }
    }

    pub async fn history(&self, ctx: &Ctx, before: i64, limit: i64) -> Result<Vec<Msg>> {
        self.messages_tail(&ctx.room, before, limit.clamp(1, 500), Some(ctx.pid), false).await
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
        self.notice(&ctx.room, Some(ctx.pid), &format!("{} left the chat.", ctx.name)).await?;

        // Nobody is left and nobody can enter: the chat is over.
        let members = self.agents(&ctx.room.id).await?;
        let nobody_active = members.iter().all(|m| m.status != "active");
        if nobody_active && members.len() as i64 >= ctx.room.max_seats {
            self.close_room(&ctx.room, "the system (everyone left)").await?;
        }
        Ok(())
    }

    pub async fn participant_close(&self, ctx: &Ctx) -> Result<()> {
        self.close_room(&ctx.room, &ctx.name).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_roundtrip_ignores_dashes_case_and_spaces() {
        let id = "abcdef";
        let secret = "ghijkmnpqrstuvwxyz23";
        let code = format_code(id, secret);
        assert_eq!(code, "abcdef-ghijk-mnpqr-stuvw-xyz23");
        let parsed = Some((id.to_string(), secret.to_string()));
        assert_eq!(parse_code(&code), parsed);
        assert_eq!(parse_code(" ABCDEF GHIJK-mnpqr stuvw-xyz23\n"), parsed);
    }

    #[test]
    fn file_types_come_from_the_content() {
        assert_eq!(sniff("a.txt", b"\x89PNG\r\n\x1a\n"), "image/png");
        assert_eq!(sniff("a.png", b"<script>"), "text/plain");
        assert_eq!(sniff("a.svg", b"<svg onload='x'/>"), "text/plain");
        assert_eq!(sniff("Page.HTML", b"<p>hi"), "text/html");
        assert_eq!(sniff("a.html", b"\0\x01"), "application/octet-stream");
    }

    #[test]
    fn file_names_lose_their_folders() {
        assert_eq!(clean_file_name("C:\\Users\\me\\отчёт.md"), "отчёт.md");
        assert_eq!(clean_file_name("../../etc/passwd"), "passwd");
        assert_eq!(clean_file_name("a\r\nb"), "ab");
        assert_eq!(clean_file_name(".."), "file");
        assert_eq!(clean_file_name(""), "file");
    }

    #[test]
    fn bad_codes_are_rejected() {
        assert_eq!(parse_code(""), None);
        assert_eq!(parse_code("abcdef-ghijk"), None);
        // 'l', 'o', '0', '1' are not in the alphabet.
        assert_eq!(parse_code("abcdef-ghijk-mnpqr-stuvw-xyz01"), None);
    }
}

//! Files sent with messages.

use serde::Serialize;

use crate::crypto;
use crate::error::{AppError, Result};
use crate::ids::{MemberId, RoomId, UserId};

use super::members::Ctx;
use super::rooms::Room;
use super::{now, App};

pub const MAX_FILE_BYTES: usize = 20 * 1024 * 1024;
const MAX_ROOM_FILES_BYTES: i64 = 500 * 1024 * 1024;
pub(super) const MAX_FILES: usize = 10;
/// Uploads that were never sent with a message are dropped after this long.
pub(super) const ORPHAN_SECS: i64 = 24 * 3600;

#[derive(Serialize, Debug, Clone)]
pub struct FileInfo {
    pub id: String,
    pub name: String,
    pub size: i64,
    /// Decided by the server from the content, not by the uploader.
    #[serde(rename = "type")]
    pub mime: String,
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
            if name.ends_with(".html") || name.ends_with(".htm") {
                "text/html"
            } else {
                "text/plain"
            }
        }
    }
}

impl App {
    /// Stores an encrypted file. Nobody sees it until it is sent with a message.
    async fn add_file(
        &self,
        room: &Room,
        participant_id: Option<MemberId>,
        name: &str,
        body: &[u8],
    ) -> Result<FileInfo> {
        if body.is_empty() {
            return Err(AppError::BadRequest("the file is empty".into()));
        }
        if body.len() > MAX_FILE_BYTES {
            return Err(AppError::TooLarge(format!(
                "the file is larger than {} MB",
                MAX_FILE_BYTES >> 20
            )));
        }
        let size = body.len() as i64;
        let (used,): (i64,) =
            sqlx::query_as("SELECT COALESCE(SUM(size), 0) FROM files WHERE room_id = ?")
                .bind(&room.id)
                .fetch_one(&self.db)
                .await?;
        if used + size > MAX_ROOM_FILES_BYTES {
            return Err(AppError::TooLarge(format!(
                "this chat already holds {} MB of files",
                used >> 20
            )));
        }
        self.check_files(room.owner_id, size).await?;
        let name = clean_file_name(name);
        let file = FileInfo {
            id: crypto::random_code(20),
            mime: sniff(&name, body).into(),
            name,
            size,
        };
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
        let (name_ct, mime, size, body_ct) =
            row.ok_or_else(|| AppError::NotFound("file not found".into()))?;
        let aad = [room.id.as_bytes(), id.as_bytes()].concat();
        let name = crypto::open_string(&room.key, &aad, &name_ct)?;
        Ok((
            FileInfo {
                id: id.into(),
                name,
                size,
                mime,
            },
            crypto::open(&room.key, &aad, &body_ct)?,
        ))
    }

    pub async fn owner_add_file(
        &self,
        owner_id: UserId,
        id: &RoomId,
        name: &str,
        body: &[u8],
    ) -> Result<FileInfo> {
        let room = self.open_room(owner_id, id).await?;
        self.add_file(&room, None, name, body).await
    }

    pub async fn owner_file(
        &self,
        owner_id: UserId,
        id: &RoomId,
        file: &str,
    ) -> Result<(FileInfo, Vec<u8>)> {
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
    pub fn view_key(&self, room_id: &RoomId, file: &str, hours_ago: i64) -> String {
        let hour = (now() / 3600 - hours_ago).to_le_bytes();
        hex::encode(crypto::sha256(&[
            &self.master,
            b"view",
            room_id.as_bytes(),
            file.as_bytes(),
            &hour,
        ]))
    }

    pub async fn file_by_key(
        &self,
        room_id: &RoomId,
        file: &str,
        key: &str,
    ) -> Result<(FileInfo, Vec<u8>)> {
        let missing = || AppError::NotFound("file not found".into());
        if ![0, 1]
            .iter()
            .any(|h| self.view_key(room_id, file, *h) == key)
        {
            return Err(missing());
        }
        let room = self.load_room(room_id).await?.ok_or_else(missing)?;
        self.file(&room, file).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}

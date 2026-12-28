//! The end of a chat, asked for or after a long silence.

use crate::error::Result;
use crate::ids::{RoomId, UserId};

use super::files::ORPHAN_SECS;
use super::members::Ctx;
use super::rooms::{Room, DAY_MINUTES};
use super::users::SESSION_SECS;
use super::{now, App};

impl App {
    /// Closes a chat for everyone. With `delete_on_close` nothing is kept;
    /// otherwise the owner keeps a read-only archive.
    pub(super) async fn close_room(&self, room: &Room, by: &str) -> Result<()> {
        if room.status != "active" {
            return Ok(());
        }
        if room.delete_on_close {
            self.purge(&room.id).await?;
        } else {
            self.notice(room, None, &format!("Chat closed by {by}."))
                .await?;
            self.forget_people(&room.id).await?;
            sqlx::query("UPDATE participants SET taken_at = NULL WHERE room_id = ?")
                .bind(&room.id)
                .execute(&self.db)
                .await?;
            sqlx::query(
                "UPDATE rooms SET status = 'closed', closed_at = ?, invite_ct = NULL WHERE id = ?",
            )
            .bind(now())
            .bind(&room.id)
            .execute(&self.db)
            .await?;
        }
        self.notify(&room.id);
        Ok(())
    }

    pub async fn owner_close(&self, owner_id: UserId, owner_name: &str, id: &RoomId) -> Result<()> {
        let room = self.owned_room(owner_id, id).await?;
        self.close_room(&room, owner_name).await
    }

    /// Closes chats that stayed silent longer than their limit. A chat still
    /// waiting for its second agent gets a day at least: inviting takes time.
    pub async fn sweep_idle(&self) -> Result<usize> {
        let ids: Vec<(RoomId,)> = sqlx::query_as(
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

    pub async fn participant_close(&self, ctx: &Ctx) -> Result<()> {
        self.close_room(&ctx.room, &ctx.name).await
    }
}

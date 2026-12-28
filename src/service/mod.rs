//! Business rules: rooms, seats, tokens, messages and the chat life cycle.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use sqlx::SqlitePool;
use tokio::sync::broadcast;

use crate::crypto::Key32;
use crate::error::{AppError, Result};
use crate::ids::RoomId;
use crate::people::Phone;

mod closing;
mod files;
mod members;
mod messages;
mod reading;
mod rooms;
mod users;

pub use files::{FileInfo, MAX_FILE_BYTES};
pub use members::{detect_os, Ctx, Joined, Member, LOST_SECS, ONLINE_SECS};
pub use messages::{NewMsg, MAX_TEXT_BYTES};
pub use reading::{is_notice, Msg, News, Quote, Waiting, MAX_WAIT_SECS};
pub use rooms::{NewRoom, Room, RoomDetail, RoomInfo, DAY_MINUTES};
pub use users::{LOGIN_TRIES, SESSION_SECS};

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Runs a change to its end even if the client hangs up halfway. A dropped
/// request drops its handler, and a chat must not be left half closed.
pub async fn to_end<T, F>(app: &Arc<App>, change: impl FnOnce(Arc<App>) -> F) -> Result<T>
where
    T: Send + 'static,
    F: Future<Output = Result<T>> + Send + 'static,
{
    tokio::spawn(change(app.clone()))
        .await
        .map_err(|e| AppError::Internal(e.into()))?
}

pub struct App {
    pub db: SqlitePool,
    pub(crate) master: Key32,
    /// Carries the id of a room whenever something changes in it, and nothing
    /// when groups or rules do.
    events: broadcast::Sender<Option<RoomId>>,
    /// Address -> (sign-in attempts, start of the window).
    attempts: Mutex<HashMap<String, (u32, i64)>>,
    /// Links for phones by the hash of their code, see [`crate::people`].
    pub(crate) phones: Mutex<HashMap<Vec<u8>, Phone>>,
    /// Held while a name is checked and taken.
    pub(crate) names: tokio::sync::Mutex<()>,
}

pub(crate) fn clean_name(raw: &str, what: &str, max_chars: usize) -> Result<String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(AppError::BadRequest(format!("{what} must not be empty")));
    }
    if name.chars().count() > max_chars {
        return Err(AppError::BadRequest(format!(
            "{what} is longer than {max_chars} characters"
        )));
    }
    if name.chars().any(|c| c.is_control()) {
        return Err(AppError::BadRequest(format!(
            "{what} contains control characters"
        )));
    }
    Ok(name.to_string())
}

/// Unlike SQLite's NOCASE this also folds Cyrillic.
fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

impl App {
    pub fn new(db: SqlitePool, master: Key32) -> Self {
        let (events, _) = broadcast::channel(256);
        App {
            db,
            master,
            events,
            attempts: Mutex::default(),
            phones: Mutex::default(),
            names: Default::default(),
        }
    }

    /// Subscribe to "something changed in room <id>" notifications.
    pub fn subscribe(&self) -> broadcast::Receiver<Option<RoomId>> {
        self.events.subscribe()
    }

    pub(crate) fn notify(&self, room_id: &RoomId) {
        let _ = self.events.send(Some(room_id.clone()));
    }

    /// Something changed that is not a matter of one chat.
    pub(crate) fn notify_all(&self) {
        let _ = self.events.send(None);
    }
}

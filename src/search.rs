//! Search over chats. Messages are encrypted, so they are opened one by one
//! while searching; nothing readable is written anywhere.

use std::collections::HashMap;

use crate::error::Result;
use crate::ids::{RoomId, UserId};
use crate::service::{App, Room};

const MAX_HITS: usize = 50;
const BATCH: i64 = 500;
/// Characters shown around what was found.
const BEFORE: usize = 32;
const AFTER: usize = 90;

/// Text around a match, split so that the match can be marked.
#[derive(Debug, PartialEq, Clone, Default)]
pub struct Snippet {
    pub before: String,
    pub found: String,
    pub after: String,
}

pub struct RoomHit {
    pub id: RoomId,
    pub active: bool,
    pub name: Snippet,
}

pub struct MsgHit {
    pub id: i64,
    pub room: RoomId,
    pub room_name: String,
    pub from: String,
    /// Written by the owner.
    pub mine: bool,
    pub at: i64,
    pub text: Snippet,
}

#[derive(Default)]
pub struct Found {
    pub rooms: Vec<RoomHit>,
    pub messages: Vec<MsgHit>,
    /// There is more than fits.
    pub more: bool,
}

/// One character for one, so that positions stay the same.
fn fold(c: char) -> char {
    match c.to_lowercase().next().unwrap_or(c) {
        'ё' => 'е',
        c => c,
    }
}

fn squeeze(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `what` is folded already.
fn find(text: &str, what: &[char], before: usize, after: usize) -> Option<Snippet> {
    let chars: Vec<char> = text.chars().collect();
    let folded: Vec<char> = chars.iter().copied().map(fold).collect();
    let at = folded.windows(what.len()).position(|w| w == what)?;
    let end = at + what.len();
    let (from, to) = (
        at.saturating_sub(before),
        end.saturating_add(after).min(chars.len()),
    );
    let cut = |a: usize, b: usize| chars[a..b].iter().collect::<String>();
    Some(Snippet {
        before: format!("{}{}", if from > 0 { "…" } else { "" }, cut(from, at)),
        found: cut(at, end),
        after: format!(
            "{}{}",
            cut(end, to),
            if to < chars.len() { "…" } else { "" }
        ),
    })
}

impl App {
    /// Names of chats and texts of messages that contain `query`; the newest
    /// first. Fewer than two characters find nothing.
    pub async fn search(&self, owner_id: UserId, query: &str) -> Result<Found> {
        let what: Vec<char> = squeeze(query).chars().map(fold).collect();
        let mut out = Found::default();
        if !(2..=100).contains(&what.len()) {
            return Ok(out);
        }
        let rooms = self.all_rooms(owner_id).await?;
        for r in &rooms {
            if let Some(name) = find(&r.name, &what, usize::MAX, usize::MAX) {
                out.rooms.push(RoomHit {
                    id: r.id.clone(),
                    active: r.status == "active",
                    name,
                });
            }
        }
        let rooms: HashMap<&str, &Room> = rooms.iter().map(|r| (r.id.as_str(), r)).collect();

        let mut last = i64::MAX;
        loop {
            let rows: Vec<(i64, RoomId, String, String, Vec<u8>, i64)> = sqlx::query_as(
                "SELECT m.id, m.room_id, m.sender, m.kind, m.body_ct, m.created_at FROM messages m \
                 JOIN rooms r ON r.id = m.room_id \
                 WHERE r.owner_id = ? AND m.id < ? AND m.kind IN ('agent', 'human', 'owner') ORDER BY m.id DESC LIMIT ?",
            )
            .bind(owner_id)
            .bind(last)
            .bind(BATCH)
            .fetch_all(&self.db)
            .await?;
            let Some(row) = rows.last() else {
                return Ok(out);
            };
            last = row.0;
            for (id, room_id, from, kind, ct, at) in rows {
                // Not there: made or deleted while we are searching.
                let Some(room) = rooms.get(room_id.as_str()) else {
                    continue;
                };
                // The same as people see: without the marks of the markup.
                let text = squeeze(&room.open_text(&ct)?.replace("**", "").replace('`', ""));
                let Some(text) = find(&text, &what, BEFORE, AFTER) else {
                    continue;
                };
                if out.messages.len() == MAX_HITS {
                    out.more = true;
                    return Ok(out);
                }
                out.messages.push(MsgHit {
                    id,
                    room_name: room.name.clone(),
                    room: room_id,
                    from,
                    mine: kind == "owner",
                    at,
                    text,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(text: &str, what: &str) -> Option<Snippet> {
        find(text, &what.chars().map(fold).collect::<Vec<_>>(), 5, 5)
    }

    #[test]
    fn case_and_yo_do_not_matter() {
        assert_eq!(f("Счёт готов", "СЧЕТ").unwrap().found, "Счёт");
        assert_eq!(f("Готово", "нет"), None);
        assert_eq!(f("", "ab"), None);
    }

    #[test]
    fn long_texts_are_cut_around_the_match() {
        let s = f("0123456789 цель 0123456789", "цель").unwrap();
        assert_eq!(
            (s.before.as_str(), s.found.as_str(), s.after.as_str()),
            ("…6789 ", "цель", " 0123…")
        );
        let s = f("цель", "цель").unwrap();
        assert_eq!((s.before.as_str(), s.after.as_str()), ("", ""));
    }
}

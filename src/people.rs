//! People who take part in a chat next to their agents.
//!
//! The watch link of an agent only shows the chat, and the agent knows it. So
//! a person asks for access with a name, the owner compares a short code and
//! agrees, and from then on the browser that asked holds a secret of its own.
//! The agent never sees that secret, and it opens nothing but the page.

use std::time::{Duration, Instant};

use serde::Serialize;

use crate::crypto;
use crate::error::{AppError, Result};
use crate::ids::{MemberId, RoomId, UserId};
use crate::service::{now, App, Ctx, Member, ONLINE_SECS, SESSION_SECS};

/// A request nobody has answered for this long is void.
pub const REQUEST_SECS: i64 = 15 * 60;
/// Requests per agent within [`REQUEST_SECS`], refused ones included, so that
/// nobody can keep ringing at the owner.
const MAX_REQUESTS: i64 = 5;
/// How long the link for a phone works.
pub const PHONE_SECS: u64 = 120;
const MAX_NAME: usize = 30;

/// Whoever has a watch page open.
pub enum Visitor {
    /// Only looks.
    Watcher,
    Waiting {
        code: String,
    },
    Refused,
    /// The owner did not answer in time.
    Expired,
    /// Could write until the owner put an end to it.
    Removed,
    Person(Box<Ctx>),
}

/// A person who asks to write.
#[derive(Serialize, Debug)]
pub struct AccessRequest {
    pub id: i64,
    pub name: String,
    /// The agent whose page they have open.
    pub agent: String,
    pub code: String,
    /// This name writes here already; the request is for one more browser.
    pub again: bool,
}

/// A link that lets one more device of the same person in, once.
pub(crate) struct Phone {
    person: MemberId,
    watch: String,
    until: Instant,
}

pub struct PhoneView {
    pub name: String,
    pub room: String,
}

/// Folds letters that look the same, so that "Mapaт" cannot pass for "Марат"
/// and "аdmin" for "admin". Signs nobody can see are left out.
pub(crate) fn skeleton(name: &str) -> String {
    name.to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_ascii_punctuation())
        .map(|c| match c {
            'а' | 'α' => 'a',
            'в' | 'β' => 'b',
            'с' => 'c',
            'е' | 'ё' | 'ε' => 'e',
            'н' | 'η' => 'h',
            'і' | 'ї' | 'ι' | 'ı' | 'l' | '1' | 'ӏ' => 'i',
            'й' => 'и',
            'ј' => 'j',
            'к' | 'κ' => 'k',
            'м' | 'μ' => 'm',
            'ν' => 'v',
            'о' | 'ο' | '0' => 'o',
            'р' | 'ρ' => 'p',
            'ѕ' => 's',
            'т' | 'τ' => 't',
            'х' | 'χ' => 'x',
            'у' | 'ү' | 'υ' => 'y',
            c => c,
        })
        .collect()
}

/// Names that would pass for the service or for the owner.
pub(crate) fn is_reserved(name: &str) -> bool {
    const NAMES: &[&str] = &[
        "system",
        "owner",
        "admin",
        "administrator",
        "agentlink",
        "система",
        "админ",
        "администратор",
        "владелец",
        "создатель",
        "создатель чата",
        "вы",
        "все",
    ];
    let name = skeleton(name);
    NAMES.iter().any(|n| skeleton(n) == name)
}

pub(crate) fn clean_person(raw: &str) -> Result<String> {
    let name = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let letter = |c: char| {
        matches!(c, 'a'..='z' | 'A'..='Z' | '\u{c0}'..='\u{24f}' | '\u{400}'..='\u{52f}')
            && c.is_alphabetic()
    };
    let fine = name
        .chars()
        .all(|c| letter(c) || c.is_ascii_digit() || " -._'".contains(c));
    if !fine || !name.chars().any(letter) || name.chars().count() > MAX_NAME {
        return Err(AppError::BadRequest(format!(
            "the name must be up to {MAX_NAME} Latin or Cyrillic letters, digits, spaces and -._'"
        )));
    }
    Ok(name)
}

fn hash(secret: &str) -> Vec<u8> {
    crypto::sha256(&[secret.as_bytes()])
}

impl App {
    /// Checks that nobody else in the chat goes by a name like this. Returns
    /// the row of the person when it is a former or present one of `agent`:
    /// they may come back, or come from another browser.
    fn check_name(
        members: &[Member],
        owner: &str,
        agent: MemberId,
        name: &str,
    ) -> Result<Option<MemberId>> {
        let taken = || {
            AppError::Conflict(format!(
                "the name '{name}' is already used in this chat; pick another"
            ))
        };
        let bones = skeleton(name);
        if is_reserved(name) || bones == skeleton(owner) {
            return Err(taken());
        }
        match members.iter().find(|m| skeleton(&m.name) == bones) {
            None => Ok(None),
            Some(m) if m.human_of == Some(agent) && m.name == name => Ok(Some(m.id)),
            Some(_) => Err(taken()),
        }
    }

    /// Somebody on the watch page of an agent wants to write. Returns the
    /// secret for their browser, worth nothing until the owner agrees.
    pub async fn ask_to_write(&self, agent: &Ctx, name: &str) -> Result<String> {
        let name = clean_person(name)?;
        let _order = self.names.lock().await;
        Self::check_name(
            &self.who(agent).await?,
            &self.owner_of(agent).await?,
            agent.pid,
            &name,
        )?;

        let since = now() - REQUEST_SECS;
        let recent: Vec<(String, MemberId)> = sqlx::query_as(
            "SELECT code, participant_id FROM person_requests WHERE room_id = ? AND created_at > ?",
        )
        .bind(&agent.room.id)
        .bind(since)
        .fetch_all(&self.db)
        .await?;
        if recent.iter().filter(|(_, pid)| *pid == agent.pid).count() as i64 >= MAX_REQUESTS {
            return Err(AppError::TooMany(
                "too many requests; try again in 15 minutes".into(),
            ));
        }
        // Two requests with one code could not be told apart.
        let code = loop {
            let n = u32::from_le_bytes(crypto::random_bytes::<4>()) % 10_000;
            let code = format!("{:02}-{:02}", n / 100, n % 100);
            if !recent.iter().any(|(c, _)| *c == code) {
                break code;
            }
        };
        let secret = crypto::random_token("alh_");
        sqlx::query(
            "INSERT INTO person_requests (room_id, participant_id, name, secret_hash, code, created_at) VALUES (?,?,?,?,?,?)",
        )
        .bind(&agent.room.id)
        .bind(agent.pid)
        .bind(&name)
        .bind(hash(&secret))
        .bind(&code)
        .bind(now())
        .execute(&self.db)
        .await?;
        self.tell_owner(
            &agent.room,
            agent.pid,
            &format!("{name} asks to write in the chat, code {code}."),
        )
        .await?;
        Ok(secret)
    }

    /// The person has changed their mind. It still counts as a request.
    pub async fn withdraw(&self, agent: &Ctx, secret: &str) -> Result<()> {
        sqlx::query("UPDATE person_requests SET state = 'withdrawn' WHERE secret_hash = ? AND participant_id = ? AND state = 'waiting'")
            .bind(hash(secret))
            .bind(agent.pid)
            .execute(&self.db)
            .await?;
        self.notify(&agent.room.id);
        Ok(())
    }

    /// Who is in front of the watch page of `agent`. A secret is only good for
    /// the page of the agent it was asked for on.
    pub async fn visitor(&self, agent: &Ctx, secret: Option<&str>) -> Result<Visitor> {
        let Some(secret) = secret else {
            return Ok(Visitor::Watcher);
        };
        let person: Option<(MemberId, String, bool)> = sqlx::query_as(
            "SELECT p.id, p.name, p.left_at IS NULL AND p.kicked = 0 FROM person_tokens t \
             JOIN participants p ON p.id = t.participant_id \
             WHERE t.token_hash = ? AND t.created_at > ? AND p.human_of = ? AND p.room_id = ?",
        )
        .bind(hash(secret))
        .bind(now() - SESSION_SECS)
        .bind(agent.pid)
        .bind(&agent.room.id)
        .fetch_optional(&self.db)
        .await?;
        match person {
            Some((pid, name, true)) => {
                return Ok(Visitor::Person(Box::new(Ctx {
                    pid,
                    name,
                    room: agent.room.clone(),
                    person: true,
                })));
            }
            Some(_) => return Ok(Visitor::Removed),
            None => {}
        }
        let request: Option<(String, String, i64)> = sqlx::query_as(
            "SELECT code, state, created_at FROM person_requests WHERE secret_hash = ? AND participant_id = ?",
        )
        .bind(hash(secret))
        .bind(agent.pid)
        .fetch_optional(&self.db)
        .await?;
        Ok(match request {
            Some((_, state, _)) if state == "refused" => Visitor::Refused,
            Some((code, state, at)) if state == "waiting" => {
                if at > now() - REQUEST_SECS {
                    Visitor::Waiting { code }
                } else {
                    Visitor::Expired
                }
            }
            _ => Visitor::Watcher,
        })
    }

    /// The page of a person is open: they are here.
    pub async fn person_is_here(&self, person: &Ctx) -> Result<()> {
        let ts = now();
        let (seen,): (i64,) = sqlx::query_as("SELECT last_seen_at FROM participants WHERE id = ?")
            .bind(person.pid)
            .fetch_one(&self.db)
            .await?;
        // Written now and then, not with every message.
        if ts - seen < 10 {
            return Ok(());
        }
        sqlx::query("UPDATE participants SET last_seen_at = ? WHERE id = ?")
            .bind(ts)
            .bind(person.pid)
            .execute(&self.db)
            .await?;
        if ts - seen > ONLINE_SECS {
            self.notify(&person.room.id);
        }
        Ok(())
    }

    /// Requests that wait for the owner. The caller has checked whose chat it is.
    pub async fn requests(&self, room_id: &RoomId) -> Result<Vec<AccessRequest>> {
        let rows: Vec<(i64, String, String, String, bool)> = sqlx::query_as(
            "SELECT r.id, r.name, p.name, r.code, EXISTS (SELECT 1 FROM participants h \
                 WHERE h.human_of = p.id AND h.name = r.name AND h.left_at IS NULL) \
             FROM person_requests r JOIN participants p ON p.id = r.participant_id \
             WHERE r.room_id = ? AND r.state = 'waiting' AND r.created_at > ? AND p.left_at IS NULL ORDER BY r.id",
        )
        .bind(room_id)
        .bind(now() - REQUEST_SECS)
        .fetch_all(&self.db)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(id, name, agent, code, again)| AccessRequest {
                id,
                name,
                agent,
                code,
                again,
            })
            .collect())
    }

    /// The owner lets a person write, or does not.
    pub async fn decide(
        &self,
        owner_id: UserId,
        room_id: &RoomId,
        request: i64,
        allow: bool,
    ) -> Result<()> {
        let room = self.open_room(owner_id, room_id).await?;
        let _order = self.names.lock().await;
        let row: Option<(MemberId, String, String, Vec<u8>)> = sqlx::query_as(
            "SELECT p.id, p.name, r.name, r.secret_hash FROM person_requests r \
             JOIN participants p ON p.id = r.participant_id \
             WHERE r.id = ? AND r.room_id = ? AND r.state = 'waiting' AND r.created_at > ? \
               AND p.left_at IS NULL AND p.kicked = 0",
        )
        .bind(request)
        .bind(&room.id)
        .bind(now() - REQUEST_SECS)
        .fetch_optional(&self.db)
        .await?;
        let (agent, agent_name, name, secret_hash) =
            row.ok_or_else(|| AppError::NotFound("this request is no longer there".into()))?;
        if !allow {
            sqlx::query("UPDATE person_requests SET state = 'refused' WHERE id = ?")
                .bind(request)
                .execute(&self.db)
                .await?;
            self.notify(&room.id);
            return Ok(());
        }
        // An agent may have come in under this name since.
        let members = self.members(&room.id).await?;
        let known = Self::check_name(&members, &self.owner_name(&room).await?, agent, &name)?;
        let writes = members
            .iter()
            .any(|m| Some(m.id) == known && m.status == "active");

        let ts = now();
        let mut tx = self.db.begin().await?;
        let person = match known {
            Some(id) => {
                if !writes {
                    // Browsers that were shut out stay out.
                    sqlx::query("DELETE FROM person_tokens WHERE participant_id = ?").bind(id).execute(&mut *tx).await?;
                    sqlx::query("UPDATE participants SET left_at = NULL, kicked = 0, last_seen_at = ? WHERE id = ?")
                        .bind(ts)
                        .bind(id)
                        .execute(&mut *tx)
                        .await?;
                }
                id
            }
            // The two hashes belong to tokens nobody has.
            None => sqlx::query(
                "INSERT INTO participants (room_id, name, token_hash, view_hash, joined_at, last_seen_at, human_of) \
                 VALUES (?,?,?,?,?,?,?)",
            )
            .bind(&room.id)
            .bind(&name)
            .bind(hash(&crypto::random_token("")))
            .bind(hash(&crypto::random_token("")))
            .bind(ts)
            .bind(ts)
            .bind(agent)
            .execute(&mut *tx)
            .await?
            .last_insert_rowid()
            .into(),
        };
        sqlx::query(
            "INSERT INTO person_tokens (token_hash, participant_id, created_at) VALUES (?,?,?)",
        )
        .bind(secret_hash)
        .bind(person)
        .bind(ts)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM person_requests WHERE id = ?")
            .bind(request)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        if !writes {
            self.notice(
                &room,
                Some(person),
                &format!("{name}, a person with {agent_name}, can now write in the chat."),
            )
            .await?;
        }
        self.notify(&room.id);
        Ok(())
    }

    /// People go together with their agent.
    pub(crate) async fn drop_people(&self, agent: MemberId) -> Result<()> {
        sqlx::query(
            "UPDATE participants SET kicked = 1, left_at = COALESCE(left_at, ?) WHERE human_of = ?",
        )
        .bind(now())
        .bind(agent)
        .execute(&self.db)
        .await?;
        sqlx::query("DELETE FROM person_requests WHERE participant_id = ?")
            .bind(agent)
            .execute(&self.db)
            .await?;
        Ok(())
    }

    /// Nobody can write in this chat any more.
    pub(crate) async fn forget_people(&self, room_id: &RoomId) -> Result<()> {
        sqlx::query("DELETE FROM person_tokens WHERE participant_id IN (SELECT id FROM participants WHERE room_id = ?)")
            .bind(room_id)
            .execute(&self.db)
            .await?;
        sqlx::query("DELETE FROM person_requests WHERE room_id = ?")
            .bind(room_id)
            .execute(&self.db)
            .await?;
        Ok(())
    }

    pub(crate) async fn sweep_people(&self) -> Result<()> {
        let ts = now();
        // The page of the person still tells for a day how it ended.
        sqlx::query("DELETE FROM person_requests WHERE created_at < ?")
            .bind(ts - 24 * 3600)
            .execute(&self.db)
            .await?;
        sqlx::query("DELETE FROM person_tokens WHERE created_at <= ?")
            .bind(ts - SESSION_SECS)
            .execute(&self.db)
            .await?;
        sqlx::query("DELETE FROM messages WHERE kind = 'request' AND created_at < ?")
            .bind(ts - REQUEST_SECS)
            .execute(&self.db)
            .await?;
        Ok(())
    }

    // --------------------------------------------------------------- phones

    /// A code for one more device of the same person. `watch` is the token of
    /// the watch link. A new code makes the one before it void.
    pub fn phone_code(&self, person: &Ctx, watch: &str) -> String {
        let code = crypto::random_code(26);
        let mut phones = self.phones.lock().unwrap_or_else(|e| e.into_inner());
        let at = Instant::now();
        phones.retain(|_, p| p.until > at && p.person != person.pid);
        phones.insert(
            hash(&code),
            Phone {
                person: person.pid,
                watch: watch.into(),
                until: at + Duration::from_secs(PHONE_SECS),
            },
        );
        code
    }

    fn void_code() -> AppError {
        AppError::Unauthorized("this link was used or is out of date".into())
    }

    /// What the link is for; does not use it up, so previews do no harm.
    pub async fn phone_look(&self, code: &str) -> Result<PhoneView> {
        let person = {
            let phones = self.phones.lock().unwrap_or_else(|e| e.into_inner());
            phones
                .get(&hash(code))
                .filter(|p| p.until > Instant::now())
                .map(|p| (p.person, p.watch.clone()))
        };
        let (person, watch) = person.ok_or_else(Self::void_code)?;
        let agent = self.auth_viewer(&watch).await?;
        let name = self
            .writer_name(&agent, person)
            .await?
            .ok_or_else(Self::void_code)?;
        Ok(PhoneView {
            name,
            room: agent.room.name,
        })
    }

    /// Uses the link up. Returns the watch token and a secret for the device.
    pub async fn phone_enter(&self, code: &str) -> Result<(String, String)> {
        let phone = {
            let mut phones = self.phones.lock().unwrap_or_else(|e| e.into_inner());
            phones
                .remove(&hash(code))
                .filter(|p| p.until > Instant::now())
        };
        let phone = phone.ok_or_else(Self::void_code)?;
        let agent = self.auth_viewer(&phone.watch).await?;
        // The owner may have put an end to it within these two minutes.
        self.writer_name(&agent, phone.person)
            .await?
            .ok_or_else(Self::void_code)?;
        let secret = crypto::random_token("alh_");
        sqlx::query(
            "INSERT INTO person_tokens (token_hash, participant_id, created_at) VALUES (?,?,?)",
        )
        .bind(hash(&secret))
        .bind(phone.person)
        .bind(now())
        .execute(&self.db)
        .await?;
        Ok((phone.watch, secret))
    }

    async fn writer_name(&self, agent: &Ctx, person: MemberId) -> Result<Option<String>> {
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT name FROM participants WHERE id = ? AND human_of = ? AND left_at IS NULL AND kicked = 0",
        )
        .bind(person)
        .bind(agent.pid)
        .fetch_optional(&self.db)
        .await?;
        Ok(row.map(|r| r.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn look_alikes_have_one_skeleton() {
        for (a, b) in [
            ("Марат", "Mapat"),
            ("admin", "аdmin"),
            ("admin", "ad\u{200b}min"),
            ("ILYA", "llya"),
            ("Андрей", "андреи\u{306}"),
        ] {
            assert_eq!(skeleton(a), skeleton(b), "{a} {b}");
        }
        assert_ne!(skeleton("Марат"), skeleton("Мара"));
        assert!(
            is_reserved("Sуstem")
                && is_reserved("Владелец")
                && is_reserved("создатель чата")
                && !is_reserved("Марат")
        );
    }

    #[test]
    fn names_of_people_are_plain() {
        assert_eq!(clean_person("  Анна   К. ").unwrap(), "Анна К.");
        assert_eq!(clean_person("Әлия O'Neil-2").unwrap(), "Әлия O'Neil-2");
        for bad in [
            "",
            "  ",
            "...",
            "12",
            "a\u{200b}b",
            "Марат, создатель чата",
            "Андреи\u{306}",
            "a<b",
            "Ｍarat",
            &"я".repeat(31),
        ] {
            assert!(clean_person(bad).is_err(), "{bad:?}");
        }
    }
}

//! Accounts of people who sign in with Google or GitHub.
//!
//! Everybody has chats of their own and sees nobody else's. The admin has the
//! password as well and no limits.

use crate::error::{AppError, Result};
use crate::ids::UserId;
use crate::oauth::{Person, SignIn};
use crate::people::{clean_person, is_reserved};
use crate::service::{now, App};

const ADMIN: &str = "admin@localhost";
/// What an account that is not the admin's may keep.
pub const MAX_ACTIVE_CHATS: i64 = 10;
pub const MAX_CHATS: i64 = 100;
pub const MAX_ACCOUNT_FILES: i64 = 100 * 1024 * 1024;

/// The name others see in a chat: the one from the profile when it can be a
/// name here, else the first part of the email.
fn name_of(person: &Person) -> String {
    let short: String = person.name.chars().take(30).collect();
    let mail = person
        .email
        .split('@')
        .next()
        .unwrap_or_default()
        .split('+')
        .next()
        .unwrap_or_default();
    let name = [short.as_str(), mail]
        .into_iter()
        .filter_map(|n| clean_person(n).ok())
        .find(|n| !is_reserved(n));
    name.unwrap_or_else(|| "Guest".into())
}

impl App {
    pub(crate) async fn admin_id(&self) -> Result<UserId> {
        let (id,): (UserId,) = sqlx::query_as("SELECT id FROM users WHERE email = ?")
            .bind(ADMIN)
            .fetch_one(&self.db)
            .await?;
        Ok(id)
    }

    /// Signs in somebody a provider has vouched for and returns their session.
    /// `TooMany` means there is no place for one more account.
    pub async fn login_person(&self, person: &Person, rules: &SignIn) -> Result<String> {
        // Not written down: whoever leaves the list stops being the admin.
        if rules.owners.contains(&person.email) {
            return self.new_session(self.admin_id().await?).await;
        }
        let mut tx = self.db.begin().await?;
        let known: Option<(UserId,)> =
            sqlx::query_as("SELECT user_id FROM identities WHERE provider = ? AND subject = ?")
                .bind(person.provider)
                .bind(&person.subject)
                .fetch_optional(&mut *tx)
                .await?;
        if let Some((id,)) = known {
            tx.commit().await?;
            return self.new_session(id).await;
        }
        // The same verified email at the other provider is the same person.
        let same: Option<(UserId,)> = sqlx::query_as("SELECT id FROM users WHERE email = ?")
            .bind(&person.email)
            .fetch_optional(&mut *tx)
            .await?;
        let id = match same {
            Some((id,)) => id,
            // One statement counts and adds, so the last place goes to one.
            None => {
                sqlx::query_as::<_, (UserId,)>(
                    "INSERT INTO users (email, name, created_at) SELECT ?1, ?2, ?3 \
                 WHERE (SELECT COUNT(*) FROM users WHERE email != ?4) < ?5 RETURNING id",
                )
                .bind(&person.email)
                .bind(name_of(person))
                .bind(now())
                .bind(ADMIN)
                .bind(rules.accounts)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| AppError::TooMany("no places for new accounts".into()))?
                .0
            }
        };
        sqlx::query(
            "INSERT INTO identities (provider, subject, user_id, created_at) VALUES (?,?,?,?)",
        )
        .bind(person.provider)
        .bind(&person.subject)
        .bind(id)
        .bind(now())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.new_session(id).await
    }

    /// Whether this account may start one more chat.
    pub(crate) async fn check_chats(&self, owner_id: UserId) -> Result<()> {
        if owner_id == self.admin_id().await? {
            return Ok(());
        }
        let (all, active): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), COALESCE(SUM(status = 'active'), 0) FROM rooms WHERE owner_id = ?",
        )
        .bind(owner_id)
        .fetch_one(&self.db)
        .await?;
        if active >= MAX_ACTIVE_CHATS {
            return Err(AppError::Conflict(format!(
                "an account can have {MAX_ACTIVE_CHATS} open chats; close one first"
            )));
        }
        if all >= MAX_CHATS {
            return Err(AppError::Conflict(format!(
                "an account can keep {MAX_CHATS} chats; delete an old one first"
            )));
        }
        Ok(())
    }

    /// Whether `size` more bytes of files fit into the account.
    pub(crate) async fn check_files(&self, owner_id: UserId, size: i64) -> Result<()> {
        if owner_id == self.admin_id().await? {
            return Ok(());
        }
        let (used,): (i64,) = sqlx::query_as(
            "SELECT COALESCE(SUM(size), 0) FROM files WHERE room_id IN (SELECT id FROM rooms WHERE owner_id = ?)",
        )
        .bind(owner_id)
        .fetch_one(&self.db)
        .await?;
        if used + size > MAX_ACCOUNT_FILES {
            return Err(AppError::TooLarge(format!(
                "the owner of this chat has no space for files left ({} MB)",
                MAX_ACCOUNT_FILES >> 20
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_come_from_the_profile_or_the_email() {
        let name = |name: &str, email: &str| {
            name_of(&Person {
                provider: "google",
                subject: "1".into(),
                email: email.into(),
                name: name.into(),
            })
        };
        assert_eq!(name("  Айгуль   Смит ", "a@x.io"), "Айгуль Смит");
        assert_eq!(name("山田", "yamada+work@x.io"), "yamada");
        assert_eq!(name("Аdmin", "admin@x.io"), "Guest");
        assert_eq!(name("", "42@x.io"), "Guest");
        assert!(name(&"я".repeat(50), "a@x.io").chars().count() == 30);
    }
}

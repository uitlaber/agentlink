//! The admin password, sign-in and sessions.

use crate::crypto;
use crate::error::{AppError, Result};
use crate::ids::UserId;

use super::{now, App};

/// Wrong passwords allowed from one address within [`LOGIN_WINDOW_SECS`].
pub const LOGIN_TRIES: u32 = 10;
const LOGIN_WINDOW_SECS: i64 = 15 * 60;
/// A sign-in lasts this long, on the server as well as in the cookie.
pub const SESSION_SECS: i64 = 30 * 24 * 3600;

impl App {
    /// Creates the admin account on first start. Returns the generated
    /// password when none was supplied, so the caller can show it once.
    pub async fn ensure_admin(&self, password: Option<String>) -> Result<Option<String>> {
        let existing: Option<(i64,)> = sqlx::query_as("SELECT id FROM users LIMIT 1")
            .fetch_optional(&self.db)
            .await?;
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
        sqlx::query("DELETE FROM api_tokens WHERE user_id = ?")
            .bind(self.admin_id().await?)
            .execute(&self.db)
            .await?;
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
                return Err(AppError::TooMany(
                    "too many wrong passwords; try again in 15 minutes".into(),
                ));
            }
            entry.0 += 1;
        }
        let token = self.login(password).await?;
        self.attempts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(address);
        Ok(token)
    }

    pub async fn login(&self, password: &str) -> Result<String> {
        let users: Vec<(UserId, Option<String>)> =
            sqlx::query_as("SELECT id, password_hash FROM users")
                .fetch_all(&self.db)
                .await?;
        for (id, hash) in users {
            if hash.is_some_and(|h| crypto::verify_password(password, &h)) {
                return self.new_session(id).await;
            }
        }
        Err(AppError::Unauthorized("wrong password".into()))
    }

    pub(crate) async fn new_session(&self, user_id: UserId) -> Result<String> {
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
    pub async fn auth_user(&self, token: &str) -> Result<(UserId, String)> {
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
}

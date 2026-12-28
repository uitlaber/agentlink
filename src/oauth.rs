//! Sign-in with Google and GitHub (OAuth 2.0, authorization code with PKCE).
//!
//! The site learns three things about a person: the account number, a verified
//! email and a name. The access token is used for that once and thrown away.

use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use reqwest::header::ACCEPT;
use reqwest::{Client, Url};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::crypto;
use crate::error::{AppError, Result};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Google,
    GitHub,
}

/// One registered application.
pub struct Provider {
    pub kind: Kind,
    pub client_id: String,
    pub client_secret: String,
    /// Where the browser goes.
    pub authorize_url: String,
    /// Where the code is exchanged for a token.
    pub token_url: String,
    /// Where the profile is read; GitHub keeps emails at `{profile_url}/emails`.
    pub profile_url: String,
}

/// What a provider says about somebody who has just signed in there.
#[derive(Debug, PartialEq)]
pub struct Person {
    pub provider: &'static str,
    /// Never changes, unlike an email or a login.
    pub subject: String,
    /// Verified by the provider, in lower case.
    pub email: String,
    pub name: String,
}

pub struct SignIn {
    pub providers: Vec<Provider>,
    /// People with these emails are the admin of the server.
    pub owners: Vec<String>,
    /// How many other people may have an account here.
    pub accounts: i64,
    http: Client,
}

impl Provider {
    pub fn google(client_id: String, client_secret: String) -> Self {
        Provider {
            kind: Kind::Google,
            client_id,
            client_secret,
            authorize_url: "https://accounts.google.com/o/oauth2/v2/auth".into(),
            token_url: "https://oauth2.googleapis.com/token".into(),
            profile_url: "https://openidconnect.googleapis.com/v1/userinfo".into(),
        }
    }

    pub fn github(client_id: String, client_secret: String) -> Self {
        Provider {
            kind: Kind::GitHub,
            client_id,
            client_secret,
            authorize_url: "https://github.com/login/oauth/authorize".into(),
            token_url: "https://github.com/login/oauth/access_token".into(),
            profile_url: "https://api.github.com/user".into(),
        }
    }

    pub fn key(&self) -> &'static str {
        match self.kind {
            Kind::Google => "google",
            Kind::GitHub => "github",
        }
    }

    /// The page of the provider that asks the person to agree. `verifier`
    /// stays in their browser: a stolen code is worth nothing without it.
    pub fn authorize(&self, back: &str, state: &str, verifier: &str) -> Result<String> {
        let mut url = Url::parse(&self.authorize_url).map_err(anyhow::Error::from)?;
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier));
        url.query_pairs_mut()
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", back)
            .append_pair("response_type", "code")
            .append_pair("state", state)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair(
                "scope",
                if self.kind == Kind::Google {
                    "openid email profile"
                } else {
                    "read:user user:email"
                },
            )
            // Several accounts in one browser: let the person choose.
            .append_pair("prompt", "select_account");
        Ok(url.into())
    }
}

#[derive(Deserialize)]
struct Token {
    access_token: String,
}

#[derive(Deserialize)]
struct GoogleProfile {
    sub: String,
    email: Option<String>,
    #[serde(default)]
    email_verified: bool,
    name: Option<String>,
}

#[derive(Deserialize)]
struct GitHubProfile {
    id: i64,
    login: String,
    name: Option<String>,
}

#[derive(Deserialize)]
struct GitHubEmail {
    email: String,
    primary: bool,
    verified: bool,
}

impl SignIn {
    pub fn new(providers: Vec<Provider>, owners: &str, accounts: i64) -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            // GitHub refuses requests without a name.
            .user_agent("agentlink")
            .build()
            .expect("the HTTP client has only fixed settings");
        let owners = owners
            .split(',')
            .map(|e| e.trim().to_lowercase())
            .filter(|e| !e.is_empty())
            .collect();
        SignIn {
            providers,
            owners,
            accounts,
            http,
        }
    }

    /// Only the password works.
    pub fn off() -> Self {
        Self::new(Vec::new(), "", 0)
    }

    pub fn provider(&self, key: &str) -> Option<&Provider> {
        self.providers.iter().find(|p| p.key() == key)
    }

    /// Exchanges the code from the provider for the person behind it. An
    /// account without a verified email is refused with `Forbidden`.
    pub async fn person(
        &self,
        p: &Provider,
        code: &str,
        verifier: &str,
        back: &str,
    ) -> Result<Person> {
        let form = [
            ("grant_type", "authorization_code"),
            ("client_id", &p.client_id),
            ("client_secret", &p.client_secret),
            ("code", code),
            ("code_verifier", verifier),
            ("redirect_uri", back),
        ];
        let token: Token = answer(self.http.post(&p.token_url).form(&form)).await?;
        let read = |url: &str| self.http.get(url).bearer_auth(&token.access_token);
        let (subject, email, name) = match p.kind {
            Kind::Google => {
                let g: GoogleProfile = answer(read(&p.profile_url)).await?;
                (
                    g.sub,
                    g.email.filter(|_| g.email_verified),
                    g.name.unwrap_or_default(),
                )
            }
            Kind::GitHub => {
                let g: GitHubProfile = answer(read(&p.profile_url)).await?;
                let emails: Vec<GitHubEmail> =
                    answer(read(&format!("{}/emails", p.profile_url))).await?;
                let email = emails
                    .into_iter()
                    .find(|e| e.primary && e.verified)
                    .map(|e| e.email);
                (
                    g.id.to_string(),
                    email,
                    g.name.filter(|n| !n.trim().is_empty()).unwrap_or(g.login),
                )
            }
        };
        let email =
            email.ok_or_else(|| AppError::Forbidden("the account has no verified email".into()))?;
        Ok(Person {
            provider: p.key(),
            subject,
            email: email.trim().to_lowercase(),
            name,
        })
    }
}

/// Errors carry the address and the status, never the secret or the token.
async fn answer<T: DeserializeOwned>(req: reqwest::RequestBuilder) -> Result<T> {
    let res = req
        .header(ACCEPT, "application/json")
        .send()
        .await
        .map_err(anyhow::Error::from)?;
    Ok(res
        .error_for_status()
        .map_err(anyhow::Error::from)?
        .json()
        .await
        .map_err(anyhow::Error::from)?)
}

/// A random string for `state` and for the PKCE verifier.
pub fn secret() -> String {
    hex::encode(crypto::random_bytes::<32>())
}

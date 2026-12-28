use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};

use agentlink::api::{self, ApiState};
use agentlink::crypto::{self, Key32};
use agentlink::db;
use agentlink::lang::{self, Lang};
use agentlink::oauth::{Provider, SignIn};
use agentlink::service::App;

/// `agentlink` runs the server, `agentlink reset-password` sets a new admin
/// password (AGENTLINK_ADMIN_PASSWORD or a generated one) and keeps all chats.
///
/// Settings come from the environment:
///   AGENTLINK_ADDR            listen address, default 0.0.0.0:7800
///   AGENTLINK_DATA            data folder (database, master key), default ./data
///   AGENTLINK_PUBLIC_URL      address shown to agents, e.g. https://chat.example.com
///   AGENTLINK_ADMIN_PASSWORD  admin password for the first start (generated if unset)
///   AGENTLINK_LANG            language until a visitor picks another: en (default) or ru
///   AGENTLINK_BEHIND_PROXY    set to 1 when a reverse proxy sets X-Forwarded-For
///   AGENTLINK_LANDING         set to 1 to show the public front page at /
///   AGENTLINK_GOOGLE_ID, AGENTLINK_GOOGLE_SECRET    sign-in with Google
///   AGENTLINK_GITHUB_ID, AGENTLINK_GITHUB_SECRET    sign-in with GitHub
///   AGENTLINK_OWNER_EMAILS    emails that sign in as the admin, with commas
///   AGENTLINK_ACCOUNTS        how many other people may have an account, default 0
///   AGENTLINK_MASTER_KEY      64 hex chars; if unset, kept in <data>/master.key
#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt::init();

    let addr = env("AGENTLINK_ADDR").unwrap_or_else(|| "0.0.0.0:7800".into());
    let data = PathBuf::from(env("AGENTLINK_DATA").unwrap_or_else(|| "data".into()));
    std::fs::create_dir_all(&data)
        .with_context(|| format!("cannot create data folder {}", data.display()))?;

    let master = load_master_key(&data)?;
    let db_path = data.join("agentlink.db");
    let pool = db::connect(&format!(
        "sqlite://{}",
        db_path.to_string_lossy().replace('\\', "/")
    ))
    .await?;
    let app = Arc::new(App::new(pool, master));

    match app.ensure_admin(env("AGENTLINK_ADMIN_PASSWORD")).await {
        Ok(Some(password)) => {
            println!("\n  Password for the site:  {password}");
            println!(
                "  It is shown only once, so save it. Forgot it? Run: agentlink reset-password\n"
            );
        }
        Ok(None) => {}
        Err(e) => return Err(anyhow!("cannot create admin account: {}", e.message())),
    }

    match std::env::args().nth(1).as_deref() {
        None => {}
        Some("reset-password") => {
            let password = app
                .reset_password(env("AGENTLINK_ADMIN_PASSWORD"))
                .await
                .map_err(|e| anyhow!("cannot reset the password: {}", e.message()))?;
            println!("\n  New password for the site:  {password}\n");
            return Ok(());
        }
        Some(other) => {
            return Err(anyhow!(
                "unknown command '{other}'; the only one is reset-password"
            ))
        }
    }

    // Close chats that stayed silent past their limit.
    let sweeper = app.clone();
    let started = agentlink::service::now();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(20));
        loop {
            tick.tick().await;
            match sweeper.sweep_idle().await {
                Ok(0) => {}
                Ok(n) => tracing::info!("closed {n} idle chat(s)"),
                Err(e) => tracing::error!("idle sweep failed: {}", e.message()),
            }
            if let Err(e) = sweeper.sweep_presence(started).await {
                tracing::error!("presence sweep failed: {}", e.message());
            }
        }
    });

    let state = ApiState {
        app,
        public_url: env("AGENTLINK_PUBLIC_URL"),
        lang: language()?,
        landing: env("AGENTLINK_LANDING").as_deref() == Some("1"),
        behind_proxy: env("AGENTLINK_BEHIND_PROXY").as_deref() == Some("1"),
        sign_in: Arc::new(sign_in()?),
    };
    if state.landing {
        tokio::spawn(agentlink::landing::count_stars());
    }
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("cannot listen on {addr}"))?;
    tracing::info!("agentlink listening on http://{addr}");
    // No graceful drain: open pages hold their live stream forever, so waiting
    // for connections to finish would never end.
    tokio::select! {
        res = axum::serve(listener, api::router(state).into_make_service_with_connect_info::<SocketAddr>()) => res?,
        _ = tokio::signal::ctrl_c() => tracing::info!("stopping"),
    }
    Ok(())
}

fn language() -> Result<&'static Lang> {
    let code = env("AGENTLINK_LANG").unwrap_or_else(|| "en".into());
    lang::find(&code).ok_or_else(|| anyhow!("AGENTLINK_LANG: there is no language '{code}'"))
}

fn sign_in() -> Result<SignIn> {
    let app = |id: &str, secret: &str| match (env(id), env(secret)) {
        (Some(id), Some(secret)) => Ok(Some((id, secret))),
        (None, None) => Ok(None),
        _ => Err(anyhow!("{id} and {secret} must be set together")),
    };
    let google = app("AGENTLINK_GOOGLE_ID", "AGENTLINK_GOOGLE_SECRET")?
        .map(|(id, s)| Provider::google(id, s));
    let github = app("AGENTLINK_GITHUB_ID", "AGENTLINK_GITHUB_SECRET")?
        .map(|(id, s)| Provider::github(id, s));
    let accounts = match env("AGENTLINK_ACCOUNTS") {
        Some(n) => n.parse().context("AGENTLINK_ACCOUNTS must be a number")?,
        None => 0,
    };
    let owners = env("AGENTLINK_OWNER_EMAILS").unwrap_or_default();
    Ok(SignIn::new(
        google.into_iter().chain(github).collect(),
        &owners,
        accounts,
    ))
}

fn env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn parse_key(hex_key: &str) -> Result<Key32> {
    hex::decode(hex_key.trim())
        .ok()
        .and_then(|b| Key32::try_from(b).ok())
        .ok_or_else(|| anyhow!("master key must be 64 hex characters"))
}

/// The master key encrypts room keys. It is kept apart from the database so a
/// copy of the database file alone cannot be read.
fn load_master_key(data: &Path) -> Result<Key32> {
    if let Some(k) = env("AGENTLINK_MASTER_KEY") {
        return parse_key(&k).context("AGENTLINK_MASTER_KEY");
    }
    let path = data.join("master.key");
    if path.exists() {
        return parse_key(&std::fs::read_to_string(&path)?)
            .with_context(|| path.display().to_string());
    }
    let key = crypto::random_bytes::<32>();
    std::fs::write(&path, hex::encode(key))
        .with_context(|| format!("cannot write {}", path.display()))?;
    tracing::info!("generated a new master key at {}", path.display());
    Ok(key)
}

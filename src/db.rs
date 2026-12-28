use std::str::FromStr;

use anyhow::Result;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS users (
    id            INTEGER PRIMARY KEY,
    email         TEXT NOT NULL UNIQUE,
    name          TEXT NOT NULL,
    password_hash TEXT,
    created_at    INTEGER NOT NULL
);

-- How people other than the admin sign in, see accounts.rs.
CREATE TABLE IF NOT EXISTS identities (
    provider   TEXT NOT NULL,
    subject    TEXT NOT NULL,
    user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (provider, subject)
);

CREATE TABLE IF NOT EXISTS api_tokens (
    token_hash BLOB PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users(id),
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS rooms (
    id               TEXT PRIMARY KEY,
    owner_id         INTEGER NOT NULL REFERENCES users(id),
    name_ct          BLOB NOT NULL,
    key_ct           BLOB NOT NULL,
    invite_hash      BLOB NOT NULL,
    invite_ct        BLOB,
    max_seats        INTEGER NOT NULL,
    status           TEXT NOT NULL DEFAULT 'active',
    delete_on_close  INTEGER NOT NULL DEFAULT 0,
    idle_days        INTEGER NOT NULL DEFAULT 7,
    created_at       INTEGER NOT NULL,
    last_activity_at INTEGER NOT NULL,
    closed_at        INTEGER
);

CREATE TABLE IF NOT EXISTS participants (
    id           INTEGER PRIMARY KEY,
    room_id      TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
    name         TEXT NOT NULL,
    token_hash   BLOB NOT NULL UNIQUE,
    view_hash    BLOB NOT NULL UNIQUE,
    joined_at    INTEGER NOT NULL,
    left_at      INTEGER,
    kicked       INTEGER NOT NULL DEFAULT 0,
    last_seen_at INTEGER NOT NULL,
    last_read_id INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS participants_room ON participants(room_id);

CREATE TABLE IF NOT EXISTS messages (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    room_id        TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
    participant_id INTEGER,
    sender         TEXT NOT NULL,
    kind           TEXT NOT NULL,
    body_ct        BLOB NOT NULL,
    created_at     INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS messages_room ON messages(room_id, id);

CREATE TABLE IF NOT EXISTS files (
    id             TEXT PRIMARY KEY,
    room_id        TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
    -- Who uploaded it; NULL is the owner of the chat.
    participant_id INTEGER,
    -- NULL until the file is sent with a message.
    message_id     INTEGER,
    name_ct        BLOB NOT NULL,
    mime           TEXT NOT NULL,
    size           INTEGER NOT NULL,
    created_at     INTEGER NOT NULL,
    body_ct        BLOB NOT NULL
);
CREATE INDEX IF NOT EXISTS files_room ON files(room_id, message_id);

CREATE TABLE IF NOT EXISTS room_groups (
    id         INTEGER PRIMARY KEY,
    owner_id   INTEGER NOT NULL REFERENCES users(id),
    name_ct    BLOB NOT NULL,
    rules_ct   BLOB,
    created_at INTEGER NOT NULL
);

-- People on the page of an agent who ask to write, see people.rs.
CREATE TABLE IF NOT EXISTS person_requests (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    room_id        TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
    participant_id INTEGER NOT NULL REFERENCES participants(id) ON DELETE CASCADE,
    name           TEXT NOT NULL,
    secret_hash    BLOB NOT NULL UNIQUE,
    code           TEXT NOT NULL,
    state          TEXT NOT NULL DEFAULT 'waiting',
    created_at     INTEGER NOT NULL
);

-- One for every browser a person writes from.
CREATE TABLE IF NOT EXISTS person_tokens (
    token_hash     BLOB PRIMARY KEY,
    participant_id INTEGER NOT NULL REFERENCES participants(id) ON DELETE CASCADE,
    created_at     INTEGER NOT NULL
);
"#;

/// Columns added after the first release: (table, column, type, how to fill
/// it in for rows that are already there).
const ADDED: &[(&str, &str, &str, &str)] = &[
    // Ids of the people a message is for, as ",3,7,"; 0 is the owner of the
    // chat and NULL is everyone.
    ("messages", "to_ids", "TEXT", ""),
    ("messages", "reply_to", "INTEGER", ""),
    // Questions with ready answers, or the answers to them. The questions also
    // have answered_by: 0 while they wait, then the id of the answer.
    ("messages", "form_ct", "BLOB", ""),
    (
        "messages",
        "answered_by",
        "INTEGER",
        "CREATE INDEX IF NOT EXISTS messages_waiting ON messages(room_id) WHERE answered_by = 0",
    ),
    // Takes the place of idle_days, which only older chats still rely on.
    ("rooms", "idle_minutes", "INTEGER", ""),
    // The last message the owner has seen. Older chats count as read.
    (
        "rooms",
        "owner_read_id",
        "INTEGER NOT NULL DEFAULT 0",
        "UPDATE rooms SET owner_read_id = COALESCE((SELECT MAX(id) FROM messages WHERE room_id = rooms.id), 0)",
    ),
    // What the agent runs on: windows, macos, linux or nothing.
    ("participants", "os", "TEXT NOT NULL DEFAULT ''", ""),
    // Who took the place of this one; 0 while the place waits for somebody.
    ("participants", "replaced_by", "INTEGER", ""),
    // When an agent that went silent was last seen; empty while it is in touch.
    ("participants", "lost_at", "INTEGER", ""),
    // Only messages with steps have it: grows with every change of any of them,
    // so that open pages can ask for what has changed.
    (
        "messages",
        "rev",
        "INTEGER",
        "CREATE INDEX IF NOT EXISTS messages_rev ON messages(rev) WHERE rev IS NOT NULL",
    ),
    ("rooms", "group_id", "INTEGER", ""),
    // What the owner asks of agents: in all chats, in a group, in one chat.
    ("rooms", "rules_ct", "BLOB", ""),
    ("users", "rules_ct", "BLOB", ""),
    // Only for people: the agent they came with.
    ("participants", "human_of", "INTEGER", ""),
    // When an agent picked up messages; empty once it is back for new ones.
    ("participants", "taken_at", "INTEGER", ""),
];

/// Opens the database (`sqlite://path` or `sqlite::memory:`) and creates the schema.
pub async fn connect(url: &str) -> Result<SqlitePool> {
    let in_memory = url.contains(":memory:");
    let opts = SqliteConnectOptions::from_str(url)?
        .create_if_missing(true)
        .foreign_keys(true)
        .journal_mode(if in_memory {
            SqliteJournalMode::Memory
        } else {
            SqliteJournalMode::Wal
        });

    // An in-memory database lives inside one connection, so the pool must keep
    // exactly that connection for its whole life.
    let pool = if in_memory {
        SqlitePoolOptions::new()
            .max_connections(1)
            .min_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
    } else {
        SqlitePoolOptions::new().max_connections(8)
    }
    .connect_with(opts)
    .await?;

    sqlx::raw_sql(SCHEMA).execute(&pool).await?;
    for (table, column, kind, fill) in ADDED {
        let (there,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM pragma_table_info(?) WHERE name = ?")
                .bind(table)
                .bind(column)
                .fetch_one(&pool)
                .await?;
        if there == 0 {
            sqlx::raw_sql(&format!(
                "ALTER TABLE {table} ADD COLUMN {column} {kind}; {fill}"
            ))
            .execute(&pool)
            .await?;
        }
    }
    Ok(pool)
}

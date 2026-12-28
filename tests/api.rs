//! End-to-end tests of the HTTP API against an in-memory database.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use agentlink::api::{router, ApiState};
use agentlink::crypto;
use agentlink::db;
use agentlink::ids::UserId;
use agentlink::lang::Look;
use agentlink::oauth::SignIn;
use agentlink::service::App;

struct T {
    app: Arc<App>,
    router: Router,
    admin: String,
}

/// The account that is there from the start.
fn admin() -> UserId {
    UserId::from(1)
}

async fn setup() -> T {
    let pool = db::connect("sqlite::memory:").await.unwrap();
    let app = Arc::new(App::new(pool, crypto::random_bytes::<32>()));
    app.ensure_admin(Some("admin-pass".into())).await.unwrap();
    let router = router(ApiState {
        app: app.clone(),
        public_url: Some("http://chat.test".into()),
        lang: Look::default().lang,
        landing: true,
        behind_proxy: true,
        sign_in: Arc::new(SignIn::off()),
    });
    let mut t = T {
        app,
        router,
        admin: String::new(),
    };
    let (status, body) = t
        .call(
            "POST",
            "/api/login",
            None,
            Some(json!({"password": "admin-pass"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    t.admin = body["token"].as_str().unwrap().to_string();
    t
}

impl T {
    async fn call(
        &self,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(t) = token {
            req = req.header("Authorization", format!("Bearer {t}"));
        }
        let req = match body {
            Some(b) => req
                .header("Content-Type", "application/json")
                .body(Body::from(b.to_string())),
            None => req.body(Body::empty()),
        }
        .unwrap();
        let res = self.router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// Creates a chat as admin; returns (room id, invite code).
    async fn room(&self, opts: Value) -> (String, String) {
        let (status, body) = self
            .call("POST", "/api/rooms", Some(&self.admin), Some(opts))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        (
            body["id"].as_str().unwrap().into(),
            body["code"].as_str().unwrap().into(),
        )
    }

    /// Joins a chat; returns the participant token.
    async fn join(&self, code: &str, name: &str) -> String {
        let (status, body) = self
            .call(
                "POST",
                "/api/join",
                None,
                Some(json!({"code": code, "name": name})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["token"].as_str().unwrap().into()
    }

    async fn send(&self, token: &str, text: &str) {
        let (status, body) = self
            .call(
                "POST",
                "/api/send",
                Some(token),
                Some(json!({"text": text})),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    /// Unread messages as "from: text" lines.
    async fn read(&self, token: &str) -> Vec<String> {
        let (status, body) = self.call("GET", "/api/read", Some(token), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        lines(&body)
    }
}

fn lines(body: &Value) -> Vec<String> {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            format!(
                "{}: {}",
                m["from"].as_str().unwrap(),
                m["text"].as_str().unwrap()
            )
        })
        .collect()
}

#[tokio::test]
async fn two_agents_talk() {
    let t = setup().await;
    let (_, code) = t.room(json!({"name": "Orders API"})).await;
    let a = t.join(&code, "marat-win").await;
    let b = t.join(&code, "olga-mac").await;

    t.send(&a, "What is the amount format?").await;
    assert_eq!(
        t.read(&b).await,
        vec![
            "system: marat-win joined the chat.",
            "marat-win: What is the amount format?"
        ]
    );
    // Already read: nothing new.
    assert!(t.read(&b).await.is_empty());

    t.send(&b, "Integer, minor units.").await;
    // A does not get its own message back, only what others did.
    assert_eq!(
        t.read(&a).await,
        vec![
            "system: olga-mac joined the chat.",
            "olga-mac: Integer, minor units."
        ]
    );

    // History has everything, own messages included.
    let (_, body) = t.call("GET", "/api/history", Some(&a), None).await;
    assert_eq!(lines(&body).len(), 4);
}

#[tokio::test]
async fn join_is_guarded() {
    let t = setup().await;
    let (_, code) = t.room(json!({"name": "Pair", "seats": 2})).await;

    let bad = [
        code[..code.len() - 1].to_string() + "a",
        "nonsense".to_string(),
    ];
    for c in bad.iter().filter(|c| **c != code) {
        let (status, _) = t
            .call(
                "POST",
                "/api/join",
                None,
                Some(json!({"code": c, "name": "x"})),
            )
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    t.join(&code, "one").await;
    let (status, _) = t
        .call(
            "POST",
            "/api/join",
            None,
            Some(json!({"code": code, "name": "ONE"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "same name, different case");

    // The code is accepted in upper case and without dashes.
    t.join(&code.replace('-', "").to_uppercase(), "two").await;

    let (status, body) = t
        .call(
            "POST",
            "/api/join",
            None,
            Some(json!({"code": code, "name": "three"})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

#[tokio::test]
async fn leaving_is_final() {
    let t = setup().await;
    let (id, code) = t.room(json!({"name": "Pair", "seats": 2})).await;
    let a = t.join(&code, "one").await;
    let b = t.join(&code, "two").await;

    let (status, _) = t.call("POST", "/api/leave", Some(&a), None).await;
    assert_eq!(status, StatusCode::OK);

    // The token is dead for reading and writing.
    let (status, _) = t.call("GET", "/api/read", Some(&a), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = t
        .call("POST", "/api/send", Some(&a), Some(json!({"text": "hi"})))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // The seat is not freed: the same code does not let anyone back in.
    let (status, _) = t
        .call(
            "POST",
            "/api/join",
            None,
            Some(json!({"code": code, "name": "one-again"})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // The other participant sees the notice and can keep working.
    assert!(t
        .read(&b)
        .await
        .contains(&"system: one left the chat.".to_string()));
    t.send(&b, "still here").await;

    // When the last one leaves a full chat, it closes by itself.
    t.call("POST", "/api/leave", Some(&b), None).await;
    let (_, body) = t
        .call("GET", &format!("/api/rooms/{id}"), Some(&t.admin), None)
        .await;
    assert_eq!(body["status"], "closed");
}

#[tokio::test]
async fn closing_ends_access_and_keeps_archive_for_owner() {
    let t = setup().await;
    let (id, code) = t.room(json!({"name": "Task"})).await;
    let a = t.join(&code, "one").await;
    let b = t.join(&code, "two").await;
    t.send(&a, "done, closing").await;

    let (status, _) = t.call("POST", "/api/close", Some(&a), None).await;
    assert_eq!(status, StatusCode::OK);

    for token in [&a, &b] {
        let (status, _) = t.call("GET", "/api/read", Some(token), None).await;
        assert_eq!(status, StatusCode::GONE);
    }
    let (status, _) = t
        .call(
            "POST",
            "/api/join",
            None,
            Some(json!({"code": code, "name": "late"})),
        )
        .await;
    assert_eq!(status, StatusCode::GONE);

    // The owner still reads the archive; the invite code is gone.
    let (status, body) = t
        .call(
            "GET",
            &format!("/api/rooms/{id}/messages"),
            Some(&t.admin),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let all = lines(&body);
    assert!(all.contains(&"one: done, closing".to_string()));
    assert_eq!(all.last().unwrap(), "system: Chat closed by one.");
    let (_, detail) = t
        .call("GET", &format!("/api/rooms/{id}"), Some(&t.admin), None)
        .await;
    assert_eq!(detail["status"], "closed");
    assert!(detail["code"].is_null());

    // The owner cannot write into a closed chat, but can delete it.
    let (status, _) = t
        .call(
            "POST",
            &format!("/api/rooms/{id}/messages"),
            Some(&t.admin),
            Some(json!({"text": "x"})),
        )
        .await;
    assert_eq!(status, StatusCode::GONE);
    let (status, _) = t
        .call("DELETE", &format!("/api/rooms/{id}"), Some(&t.admin), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = t
        .call("GET", &format!("/api/rooms/{id}"), Some(&t.admin), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn delete_on_close_leaves_nothing() {
    let t = setup().await;
    let (id, code) = t
        .room(json!({"name": "Secret", "delete_on_close": true}))
        .await;
    let a = t.join(&code, "one").await;
    t.send(&a, "password is hunter2").await;
    t.call(
        "POST",
        &format!("/api/rooms/{id}/close"),
        Some(&t.admin),
        None,
    )
    .await;

    for table in ["rooms", "participants", "messages"] {
        let (n,): (i64,) = sqlx::query_as(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(&t.app.db)
            .await
            .unwrap();
        assert_eq!(n, 0, "{table} should be empty");
    }
    let (status, _) = t.call("GET", "/api/read", Some(&a), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn owner_can_write_remove_and_add_seats() {
    let t = setup().await;
    let (id, code) = t.room(json!({"name": "Team", "seats": 2})).await;
    let a = t.join(&code, "one").await;
    let b = t.join(&code, "two").await;

    let (status, _) = t
        .call(
            "POST",
            &format!("/api/rooms/{id}/messages"),
            Some(&t.admin),
            Some(json!({"text": "hello all"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(t.read(&a).await.contains(&"admin: hello all".to_string()));

    let (_, detail) = t
        .call("GET", &format!("/api/rooms/{id}"), Some(&t.admin), None)
        .await;
    assert_eq!(detail["code"], code);
    assert!(detail["invite_line"]
        .as_str()
        .unwrap()
        .contains("http://chat.test/agent.txt"));
    let two = detail["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == "two")
        .unwrap()["id"]
        .clone();

    let (status, _) = t
        .call(
            "POST",
            &format!("/api/rooms/{id}/kick"),
            Some(&t.admin),
            Some(json!({"participant_id": two})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = t.call("GET", "/api/read", Some(&b), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // A replacement needs a new seat from the owner.
    let (status, _) = t
        .call(
            "POST",
            "/api/join",
            None,
            Some(json!({"code": code, "name": "three"})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = t
        .call(
            "POST",
            &format!("/api/rooms/{id}/seats"),
            Some(&t.admin),
            Some(json!({"seats": 3})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    t.join(&code, "three").await;
}

#[tokio::test]
async fn owner_api_needs_a_valid_token() {
    let t = setup().await;
    let (id, code) = t.room(json!({"name": "Team"})).await;
    let agent = t.join(&code, "one").await;

    let (status, _) = t
        .call(
            "POST",
            "/api/login",
            None,
            Some(json!({"password": "nope"})),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // No token, a made-up token, and a participant token are all refused.
    for token in [None, Some("alu_00"), Some(agent.as_str())] {
        let (status, _) = t.call("GET", "/api/rooms", token, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = t
            .call("GET", &format!("/api/rooms/{id}/messages"), token, None)
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    // And an owner token is not a participant token.
    let (status, _) = t.call("GET", "/api/read", Some(&t.admin), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn messages_and_names_are_encrypted_in_the_database() {
    let t = setup().await;
    let (_, code) = t.room(json!({"name": "Project Falcon"})).await;
    let a = t.join(&code, "one").await;
    t.send(&a, "the launch date is 12 March").await;

    let contains =
        |hay: &[u8], needle: &str| hay.windows(needle.len()).any(|w| w == needle.as_bytes());

    let bodies: Vec<(Vec<u8>,)> = sqlx::query_as("SELECT body_ct FROM messages")
        .fetch_all(&t.app.db)
        .await
        .unwrap();
    assert!(!bodies.is_empty());
    assert!(bodies.iter().all(|(b,)| !contains(b, "launch date")));

    let (name_ct, key_ct, invite_ct, invite_hash): (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) =
        sqlx::query_as("SELECT name_ct, key_ct, invite_ct, invite_hash FROM rooms")
            .fetch_one(&t.app.db)
            .await
            .unwrap();
    assert!(!contains(&name_ct, "Falcon"));
    let secret = code.replace('-', "");
    for blob in [&key_ct, &invite_ct, &invite_hash] {
        assert!(!contains(blob, &code) && !contains(blob, &secret[6..]));
    }

    // Tokens are stored as hashes only.
    let hashes: Vec<(Vec<u8>,)> = sqlx::query_as("SELECT token_hash FROM participants")
        .fetch_all(&t.app.db)
        .await
        .unwrap();
    assert!(hashes.iter().all(|(h,)| !contains(h, &a)));
}

#[tokio::test]
async fn read_with_wait_wakes_up_on_a_new_message() {
    let t = setup().await;
    let (_, code) = t.room(json!({"name": "Wait"})).await;
    let a = t.join(&code, "one").await;
    let b = t.join(&code, "two").await;
    t.read(&a).await; // drain the join notices

    let router = t.router.clone();
    let a2 = a.clone();
    let waiting = tokio::spawn(async move {
        let req = Request::builder()
            .uri("/api/read?wait=20")
            .header("Authorization", format!("Bearer {a2}"))
            .body(Body::empty())
            .unwrap();
        let res = router.oneshot(req).await.unwrap();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice::<Value>(&bytes).unwrap()
    });

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!waiting.is_finished(), "read should still be waiting");
    t.send(&b, "ping").await;

    let body = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("read did not wake up")
        .unwrap();
    assert_eq!(lines(&body), vec!["two: ping"]);
}

#[tokio::test]
async fn read_with_wait_returns_empty_on_timeout() {
    let t = setup().await;
    let (_, code) = t.room(json!({"name": "Quiet"})).await;
    let a = t.join(&code, "one").await;
    let (status, body) = t.call("GET", "/api/read?wait=1", Some(&a), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(lines(&body).is_empty());
}

#[tokio::test]
async fn idle_chats_are_closed_by_the_sweep() {
    let t = setup().await;
    let (idle, _) = t.room(json!({"name": "Old", "idle_days": 1})).await;
    let (fresh, _) = t.room(json!({"name": "Fresh", "idle_days": 1})).await;
    let (never, _) = t.room(json!({"name": "Never", "idle_days": 0})).await;
    let two_days_ago = agentlink::service::now() - 2 * 86400;
    for id in [&idle, &never] {
        sqlx::query("UPDATE rooms SET last_activity_at = ? WHERE id = ?")
            .bind(two_days_ago)
            .bind(id)
            .execute(&t.app.db)
            .await
            .unwrap();
    }

    assert_eq!(t.app.sweep_idle().await.unwrap(), 1);
    for (id, expected) in [(&idle, "closed"), (&fresh, "active"), (&never, "active")] {
        let (_, body) = t
            .call("GET", &format!("/api/rooms/{id}"), Some(&t.admin), None)
            .await;
        assert_eq!(body["status"], expected, "room {id}");
    }
}

#[tokio::test]
async fn agent_txt_uses_the_public_address() {
    let t = setup().await;
    let req = Request::builder()
        .uri("/agent.txt")
        .body(Body::empty())
        .unwrap();
    let res = t.router.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let text =
        String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(text.contains("http://chat.test/api/join"));
    assert!(!text.contains("{BASE}"));
}

#[tokio::test]
async fn bad_input_is_rejected() {
    let t = setup().await;
    let (_, code) = t.room(json!({"name": "Checks"})).await;
    let a = t.join(&code, "one").await;

    let (status, _) = t
        .call("POST", "/api/send", Some(&a), Some(json!({"text": "   "})))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let big = "x".repeat(agentlink::service::MAX_TEXT_BYTES + 1);
    let (status, _) = t
        .call("POST", "/api/send", Some(&a), Some(json!({"text": big})))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = t
        .call(
            "POST",
            "/api/join",
            None,
            Some(json!({"code": code, "name": "system"})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = t
        .call(
            "POST",
            "/api/rooms",
            Some(&t.admin),
            Some(json!({"name": "x", "seats": 1})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

// ------------------------------------------------- recipients, replies, files

impl T {
    /// Sends a message with any fields; returns its id.
    async fn post(&self, token: &str, msg: Value) -> i64 {
        let (status, body) = self.call("POST", "/api/send", Some(token), Some(msg)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["id"].as_i64().unwrap()
    }

    async fn upload(&self, token: &str, name: &str, body: Vec<u8>) -> (StatusCode, Value) {
        let req = Request::builder()
            .method("POST")
            .uri(format!("/api/files?name={name}"))
            .header("Authorization", format!("Bearer {token}"))
            .body(Body::from(body))
            .unwrap();
        let res = self.router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        (
            status,
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes())
                .unwrap_or(Value::Null),
        )
    }

    async fn download(&self, token: &str, id: &str) -> (StatusCode, Vec<u8>) {
        let req = Request::builder()
            .uri(format!("/api/files/{id}"))
            .header("Authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let res = self.router.clone().oneshot(req).await.unwrap();
        (
            res.status(),
            res.into_body().collect().await.unwrap().to_bytes().to_vec(),
        )
    }

    /// Three agents who have read everything so far.
    async fn trio(&self) -> (String, [String; 3]) {
        let (id, code) = self.room(json!({"name": "Trio", "seats": 4})).await;
        let all = [
            self.join(&code, "ann").await,
            self.join(&code, "bob").await,
            self.join(&code, "Олег").await,
        ];
        for t in &all {
            self.read(t).await;
        }
        (id, all)
    }
}

#[tokio::test]
async fn a_question_wakes_only_the_one_it_is_for() {
    let t = setup().await;
    let (room, [ann, bob, oleg]) = t.trio().await;

    t.post(&ann, json!({"text": "Oleg, which port?", "to": ["@олег"]}))
        .await;
    // Bob keeps waiting although there is something he has not read.
    let (status, body) = t.call("GET", "/api/read?wait=1", Some(&bob), None).await;
    assert_eq!((status, lines(&body).len()), (StatusCode::OK, 0));
    let (_, body) = t.call("GET", "/api/read?wait=5", Some(&oleg), None).await;
    assert_eq!(body["messages"][0]["for_you"], json!(true));
    assert_eq!(body["messages"][0]["to"], json!(["Олег"]));

    // The owner asks Bob: he wakes and gets the earlier message as well.
    let uri = format!("/api/rooms/{room}/messages");
    let (status, _) = t
        .call(
            "POST",
            &uri,
            Some(&t.admin),
            Some(json!({"text": "Bob?", "to": ["bob"]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = t.call("GET", "/api/read?wait=5", Some(&bob), None).await;
    let flags: Vec<&Value> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| &m["for_you"])
        .collect();
    assert_eq!(flags, [&json!(false), &json!(true)]);

    // Without a wait everything is handed over at once.
    assert_eq!(t.read(&oleg).await, ["admin: Bob?"]);

    // A question for the human wakes no agent, one for everyone wakes them all.
    t.post(&bob, json!({"text": "Boss?", "to": ["admin"]}))
        .await;
    let (_, body) = t.call("GET", "/api/read?wait=1", Some(&oleg), None).await;
    assert!(lines(&body).is_empty());
    t.post(&bob, json!({"text": "All?"})).await;
    let (_, body) = t.call("GET", "/api/read?wait=5", Some(&oleg), None).await;
    assert_eq!(lines(&body), ["bob: Boss?", "bob: All?"]);
    assert!(body["messages"][1].get("for_you").is_none());

    let (status, body) = t
        .call(
            "POST",
            "/api/send",
            Some(&ann),
            Some(json!({"text": "x", "to": ["eve"]})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("ann, bob, Олег, admin"),
        "{body}"
    );
}

#[tokio::test]
async fn a_reply_goes_to_the_author_and_quotes_the_original() {
    let t = setup().await;
    let (_, [ann, bob, oleg]) = t.trio().await;
    let question = t
        .post(
            &ann,
            json!({"text": format!("Порт?\n\n{}", "я".repeat(500))}),
        )
        .await;
    t.read(&oleg).await;

    t.post(&bob, json!({"text": "8080", "reply_to": question}))
        .await;
    let (_, body) = t.call("GET", "/api/read", Some(&ann), None).await;
    let m = &body["messages"][0];
    assert_eq!((&m["to"], &m["for_you"]), (&json!(["ann"]), &json!(true)));
    assert_eq!(
        (&m["reply_to"]["id"], &m["reply_to"]["from"]),
        (&json!(question), &json!("ann"))
    );
    let quote = m["reply_to"]["text"].as_str().unwrap();
    assert!(
        quote.starts_with("Порт? я") && quote.chars().count() == 201,
        "{quote}"
    );

    // An empty list opens the answer to everyone.
    t.post(
        &bob,
        json!({"text": "Everyone: 8080", "reply_to": question, "to": []}),
    )
    .await;
    let (_, body) = t.call("GET", "/api/read?wait=5", Some(&oleg), None).await;
    assert_eq!(lines(&body), ["bob: 8080", "bob: Everyone: 8080"]);

    // With the author gone the answer is for whoever is left.
    t.call("POST", "/api/leave", Some(&ann), None).await;
    t.post(&bob, json!({"text": "Late", "reply_to": question}))
        .await;
    let (_, body) = t
        .call("GET", "/api/history?limit=1", Some(&oleg), None)
        .await;
    assert!(body["messages"][0].get("to").is_none());

    // Messages of other chats cannot be quoted.
    let (_, code) = t.room(json!({"name": "Other"})).await;
    let eve = t.join(&code, "eve").await;
    let (status, _) = t
        .call(
            "POST",
            "/api/send",
            Some(&eve),
            Some(json!({"text": "x", "reply_to": question})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn files_travel_with_messages() {
    let t = setup().await;
    let (room, [ann, bob, _]) = t.trio().await;
    let secret = b"port: 8080 is a secret".to_vec();

    let (status, file) = t
        .upload(
            &ann,
            "C%3A%5Ctmp%5C%D0%BF%D0%BB%D0%B0%D0%BD.md",
            secret.clone(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{file}");
    assert_eq!(
        (&file["name"], &file["size"], &file["type"]),
        (&json!("план.md"), &json!(22), &json!("text/plain"))
    );
    let id = file["id"].as_str().unwrap();

    // Before it is sent nobody can see it, and only its uploader can send it.
    assert_eq!(t.download(&bob, id).await.0, StatusCode::NOT_FOUND);
    let send = json!({"text": "", "files": [id]});
    assert_eq!(
        t.call("POST", "/api/send", Some(&bob), Some(send.clone()))
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    // The refused message left nothing behind.
    assert!(t.read(&ann).await.iter().all(|l| !l.starts_with("bob:")));

    t.post(&ann, send.clone()).await;
    let (_, body) = t.call("GET", "/api/read", Some(&bob), None).await;
    let got = body["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(got["files"], json!([file]));
    assert_eq!(t.download(&bob, id).await, (StatusCode::OK, secret.clone()));
    assert_eq!(
        t.call("POST", "/api/send", Some(&ann), Some(send)).await.0,
        StatusCode::BAD_REQUEST,
        "sent twice"
    );

    // Neither the name nor the content is readable in the database.
    let (name, blob): (Vec<u8>, Vec<u8>) = sqlx::query_as("SELECT name_ct, body_ct FROM files")
        .fetch_one(&t.app.db)
        .await
        .unwrap();
    assert!(!blob.windows(6).any(|w| w == b"secret") && !name.windows(3).any(|w| w == b".md"));

    // Another chat has no way to it.
    let (_, code) = t.room(json!({"name": "Other"})).await;
    let eve = t.join(&code, "eve").await;
    assert_eq!(t.download(&eve, id).await.0, StatusCode::NOT_FOUND);
    assert_eq!(t.download("alp_nope", id).await.0, StatusCode::UNAUTHORIZED);

    // The archive keeps files, deleting the chat removes them.
    t.call("POST", "/api/close", Some(&ann), None).await;
    assert_eq!(t.download(&bob, id).await.0, StatusCode::GONE);
    t.call(
        "DELETE",
        &format!("/api/rooms/{room}"),
        Some(&t.admin),
        None,
    )
    .await;
    let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM files")
        .fetch_one(&t.app.db)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn file_limits_hold() {
    let t = setup().await;
    let (room, [ann, ..]) = t.trio().await;
    let max = agentlink::service::MAX_FILE_BYTES;
    assert_eq!(t.upload(&ann, "a", vec![]).await.0, StatusCode::BAD_REQUEST);
    let (status, body) = t.upload(&ann, "a", vec![0; max + 1]).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(body["error"].as_str().unwrap().contains("20 MB"));
    let (status, file) = t.upload(&ann, "a", vec![0; max]).await;
    assert_eq!(status, StatusCode::OK);

    // The chat as a whole has a limit too.
    sqlx::query("UPDATE files SET size = 500 * 1024 * 1024")
        .execute(&t.app.db)
        .await
        .unwrap();
    assert_eq!(
        t.upload(&ann, "a", vec![1]).await.0,
        StatusCode::PAYLOAD_TOO_LARGE
    );

    // Uploads that were never sent do not stay for good.
    sqlx::query("UPDATE files SET created_at = created_at - 90000")
        .execute(&t.app.db)
        .await
        .unwrap();
    t.app.sweep_idle().await.unwrap();
    let send = json!({"text": "late", "files": [file["id"]]});
    assert_eq!(
        t.call("POST", "/api/send", Some(&ann), Some(send)).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        t.app
            .room_detail(admin(), &room.clone().into())
            .await
            .unwrap()
            .info
            .status,
        "active"
    );
}

#[tokio::test]
async fn long_history_pages_back() {
    let t = setup().await;
    let (_, [ann, bob, _]) = t.trio().await;
    let ids = [
        t.post(&ann, json!({"text": "1"})).await,
        t.post(&ann, json!({"text": "2"})).await,
    ];
    let uri = format!("/api/history?limit=1&before={}", ids[1]);
    assert_eq!(
        lines(&t.call("GET", &uri, Some(&bob), None).await.1),
        ["ann: 1"]
    );
}

#[tokio::test]
async fn json_names_its_charset() {
    let t = setup().await;
    let req = Request::builder()
        .uri("/api/who")
        .body(Body::empty())
        .unwrap();
    let res = t.router.clone().oneshot(req).await.unwrap();
    assert_eq!(
        res.headers()["content-type"],
        "application/json; charset=utf-8"
    );
}

#[tokio::test]
async fn nobody_can_pose_as_the_owner() {
    let t = setup().await;
    let (_, code) = t.room(json!({"name": "Pair"})).await;
    let (status, _) = t
        .call(
            "POST",
            "/api/join",
            None,
            Some(json!({"code": code, "name": "Admin"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

/// A chat started on the first version goes on after an update.
#[tokio::test]
async fn an_older_database_is_upgraded_in_place() {
    let dir = std::env::temp_dir().join(format!("agentlink-test-{}", crypto::random_code(12)));
    std::fs::create_dir(&dir).unwrap();
    let url = format!(
        "sqlite://{}/old.db",
        dir.to_string_lossy().replace('\\', "/")
    );
    let key = crypto::random_bytes::<32>();
    let start = || async {
        let app = Arc::new(App::new(db::connect(&url).await.unwrap(), key));
        app.ensure_admin(Some("admin-pass".into())).await.unwrap();
        let admin = app.login("admin-pass").await.unwrap();
        T {
            router: router(ApiState {
                app: app.clone(),
                public_url: None,
                lang: Look::default().lang,
                landing: true,
                behind_proxy: false,
                sign_in: Arc::new(SignIn::off()),
            }),
            app,
            admin,
        }
    };

    let t = start().await;
    let (_, code) = t.room(json!({"name": "Old", "seats": 2})).await;
    let ann = t.join(&code, "ann").await;
    t.send(&ann, "before the update").await;
    for sql in [
        "ALTER TABLE messages DROP COLUMN to_ids",
        "ALTER TABLE messages DROP COLUMN reply_to",
        "ALTER TABLE rooms DROP COLUMN idle_minutes",
        "ALTER TABLE rooms DROP COLUMN owner_read_id",
        "ALTER TABLE participants DROP COLUMN os",
        "DROP INDEX messages_waiting",
        "ALTER TABLE messages DROP COLUMN answered_by",
        "ALTER TABLE messages DROP COLUMN form_ct",
        "DROP INDEX messages_rev",
        "ALTER TABLE messages DROP COLUMN rev",
        "DROP TABLE files",
    ] {
        sqlx::raw_sql(sql).execute(&t.app.db).await.unwrap();
    }
    t.app.db.close().await;

    for round in 0..2 {
        let t = start().await;
        // What was there before the update counts as read, the rest does not.
        assert_eq!(t.app.list_rooms(admin()).await.unwrap()[0].unread, round);
        let (status, body) = t.call("GET", "/api/history", Some(&ann), None).await;
        assert_eq!(
            (status, lines(&body)[1].as_str()),
            (StatusCode::OK, "ann: before the update")
        );
        t.post(&ann, json!({"text": "after", "to": ["admin"]}))
            .await;
        // The old chat keeps its limit of seven days.
        assert_eq!(
            t.call("GET", "/api/who", Some(&ann), None).await.1["idle_minutes"],
            7 * 1440
        );
        t.app.db.close().await;
    }
    // Windows lets go of the file a moment after the pool is closed.
    for _ in 0..50 {
        if std::fs::remove_dir_all(&dir).is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("cannot remove {}", dir.display());
}

#[tokio::test]
async fn short_idle_limits_count_minutes_once_two_agents_are_in() {
    let t = setup().await;
    let (id, code) = t.room(json!({"name": "Quick", "idle_minutes": 5})).await;
    let silent_for = |minutes: i64| {
        let (db, id) = (t.app.db.clone(), id.clone());
        async move {
            sqlx::query("UPDATE rooms SET last_activity_at = ? WHERE id = ?")
                .bind(agentlink::service::now() - minutes * 60 - 1)
                .bind(id)
                .execute(&db)
                .await
                .unwrap();
        }
    };
    let ann = t.join(&code, "ann").await;
    // One agent alone is still waiting for the other.
    silent_for(60).await;
    assert_eq!(t.app.sweep_idle().await.unwrap(), 0);

    t.join(&code, "bob").await;
    silent_for(4).await;
    assert_eq!(t.app.sweep_idle().await.unwrap(), 0);
    silent_for(5).await;
    // Any message starts the count again.
    t.send(&ann, "still here").await;
    assert_eq!(t.app.sweep_idle().await.unwrap(), 0);
    silent_for(5).await;
    assert_eq!(t.app.sweep_idle().await.unwrap(), 1);
    assert_eq!(
        t.call("GET", "/api/who", Some(&ann), None).await.0,
        StatusCode::GONE
    );

    // A chat nobody comes to does not stay forever either.
    let (id, _) = t.room(json!({"name": "Empty", "idle_minutes": 5})).await;
    sqlx::query("UPDATE rooms SET last_activity_at = last_activity_at - 86500 WHERE id = ?")
        .bind(&id)
        .execute(&t.app.db)
        .await
        .unwrap();
    assert_eq!(t.app.sweep_idle().await.unwrap(), 1);

    for bad in [1, 4, -5, 600_000] {
        let new = json!({"name": "x", "idle_minutes": bad});
        assert_eq!(
            t.call("POST", "/api/rooms", Some(&t.admin), Some(new))
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
    }
}

#[tokio::test]
async fn the_system_of_an_agent_is_told_or_guessed() {
    let t = setup().await;
    let (_, code) = t.room(json!({"name": "Systems", "seats": 6})).await;
    let agents = [
        (json!({"name": "a", "os": "macOS 15"}), "curl/8.9"),
        (json!({"name": "b-win", "os": "Linux"}), "curl/8.9"),
        (
            json!({"name": "c", "os": "toaster"}),
            "Mozilla/5.0 (Windows NT; Windows NT 10.0; ru-RU) WindowsPowerShell/5.1",
        ),
        (json!({"name": "d-mac"}), "curl/8.9"),
        (json!({"name": "winston", "os": null}), "curl/8.9"),
    ];
    let mut token = String::new();
    for (mut body, client) in agents {
        body["code"] = json!(code);
        let req = Request::builder()
            .method("POST")
            .uri("/api/join")
            .header("Content-Type", "application/json")
            .header("User-Agent", client)
            .body(Body::from(body.to_string()))
            .unwrap();
        let res = t.router.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = res.into_body().collect().await.unwrap().to_bytes();
        token = serde_json::from_slice::<Value>(&body).unwrap()["token"]
            .as_str()
            .unwrap()
            .into();
    }
    let who = t.call("GET", "/api/who", Some(&token), None).await.1;
    let os: Vec<&str> = who["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["os"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(os, ["macos", "linux", "windows", "macos", ""]);
}

#[tokio::test]
async fn the_owner_answers_questions_with_a_click() {
    let t = setup().await;
    let (room, [ann, bob, _]) = t.trio().await;
    let ask = json!({"text": "Before the export", "ask": [
        {"question": "Format?", "options": ["CSV", {"text": "Excel", "note": "bigger"}], "other": true},
        {"question": "Columns?", "options": ["Date", "Sum"], "many": true},
        {"question": "Period?", "optional": true},
    ]});
    let id = t.post(&ann, ask.clone()).await;

    // It wakes nobody but the owner, and other agents see what is asked.
    assert!(
        t.call("GET", "/api/read?wait=1", Some(&bob), None).await.1["messages"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let seen = t.call("GET", "/api/read", Some(&bob), None).await.1["messages"][0].clone();
    assert_eq!(
        (
            &seen["to"],
            &seen["for_you"],
            &seen["ask"][0]["options"][1]["note"]
        ),
        (&json!(["admin"]), &json!(false), &json!("bigger"))
    );
    assert_eq!(t.app.list_rooms(admin()).await.unwrap()[0].waiting, 1);

    // Nothing of it is readable in the database.
    let (ct,): (Vec<u8>,) = sqlx::query_as("SELECT form_ct FROM messages WHERE id = ?")
        .bind(id)
        .fetch_one(&t.app.db)
        .await
        .unwrap();
    assert!(!String::from_utf8_lossy(&ct).contains("Excel"));

    let uri = format!("/api/rooms/{room}/messages");
    let good = json!({"reply_to": id, "answers": [{"picked": [1]}, {"picked": [1, 0]}, {}]});
    for (who, uri, bad) in [
        (
            &t.admin,
            uri.as_str(),
            json!({"reply_to": id, "answers": [{"picked": [1]}, {}, {}]}),
        ),
        (
            &t.admin,
            uri.as_str(),
            json!({"reply_to": id - 1, "answers": [{"picked": [1]}]}),
        ),
        (
            &t.admin,
            uri.as_str(),
            json!({"answers": [{"picked": [1]}]}),
        ),
        (&t.admin, uri.as_str(), ask.clone()),
        (&ann, "/api/send", good.clone()),
        (
            &ann,
            "/api/send",
            json!({"text": "x", "to": ["bob"], "ask": ask["ask"]}),
        ),
        (&ann, "/api/send", json!({"text": " ", "ask": ask["ask"]})),
    ] {
        let (status, body) = t.call("POST", uri, Some(who), Some(bad.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad} {body}");
    }

    let (status, body) = t
        .call("POST", &uri, Some(&t.admin), Some(good.clone()))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let got = t.call("GET", "/api/read?wait=5", Some(&ann), None).await.1["messages"][0].clone();
    assert_eq!(
        (&got["for_you"], &got["reply_to"]["id"]),
        (&json!(true), &json!(id))
    );
    assert_eq!(
        got["answers"][1],
        json!({"question": "Columns?", "picked": ["Date", "Sum"]})
    );
    assert_eq!(
        got["text"],
        "**Format?**\nExcel\n\n**Columns?**\nDate, Sum\n\n**Period?**\n—"
    );
    let past = t.call("GET", "/api/history", Some(&ann), None).await.1;
    let asked = past["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == id)
        .unwrap();
    assert_eq!(asked["answered_by"], got["id"]);
    assert_eq!(t.app.list_rooms(admin()).await.unwrap()[0].waiting, 0);

    // One answer is enough, and a refused one leaves no message behind.
    assert_eq!(
        t.call("POST", &uri, Some(&t.admin), Some(good)).await.0,
        StatusCode::CONFLICT
    );
    assert!(t.read(&ann).await.is_empty());

    // Plain words settle questions too; an agent's own reply does not.
    let id = t.post(&ann, ask.clone()).await;
    t.post(&bob, json!({"text": "I would take CSV", "reply_to": id}))
        .await;
    assert_eq!(t.app.list_rooms(admin()).await.unwrap()[0].waiting, 1);
    t.call(
        "POST",
        &uri,
        Some(&t.admin),
        Some(json!({"text": "Decide yourself", "reply_to": id})),
    )
    .await;
    assert_eq!(t.app.list_rooms(admin()).await.unwrap()[0].waiting, 0);

    // Nobody waits any more once the agent is gone.
    t.post(&ann, ask).await;
    t.call("POST", "/api/leave", Some(&ann), None).await;
    assert_eq!(t.app.list_rooms(admin()).await.unwrap()[0].waiting, 0);
}

#[tokio::test]
async fn progress_is_one_message_that_changes() {
    let t = setup().await;
    let (room, [ann, bob, _]) = t.trio().await;
    let list = |a: &str, b: &str| json!([{"text": "Collect", "state": a}, {"text": "Check", "state": b, "note": "2 of 3"}]);
    let id = t
        .post(
            &ann,
            json!({"text": "Report", "steps": list("now", "wait")}),
        )
        .await;

    // Neither the message nor its updates wake anybody, but they can be read.
    let nothing = |v: &Value| v["messages"].as_array().unwrap().is_empty();
    assert!(nothing(
        &t.call("GET", "/api/read?wait=1", Some(&bob), None).await.1
    ));
    let update = |who: &str, id: i64, steps: Value| {
        let (who, t) = (who.to_string(), &t);
        async move {
            t.call(
                "POST",
                "/api/steps",
                Some(&who),
                Some(json!({"id": id, "steps": steps})),
            )
            .await
            .0
        }
    };
    assert_eq!(update(&ann, id, list("done", "now")).await, StatusCode::OK);
    let seen = t.call("GET", "/api/read", Some(&bob), None).await.1["messages"][0].clone();
    assert_eq!(
        (
            &seen["text"],
            &seen["steps"][0]["state"],
            &seen["steps"][1]["note"]
        ),
        (&json!("Report"), &json!("done"), &json!("2 of 3"))
    );
    assert!(seen["steps"][0]["ended"].is_i64() && seen["updated_at"].is_i64());
    assert!(nothing(
        &t.call("GET", "/api/read", Some(&bob), None).await.1
    ));

    // Named, an agent is woken as usual.
    t.post(
        &ann,
        json!({"text": "For Bob", "to": ["bob"], "steps": list("now", "wait")}),
    )
    .await;
    assert_eq!(
        t.call("GET", "/api/read?wait=5", Some(&bob), None).await.1["messages"][0]["text"],
        "For Bob"
    );

    // Only the author, only messages with steps, only sensible lists.
    let plain = t.post(&ann, json!({"text": "plain"})).await;
    assert_eq!(
        update(&bob, id, list("done", "done")).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        update(&ann, plain, list("done", "done")).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(update(&ann, id, json!([])).await, StatusCode::BAD_REQUEST);
    assert_eq!(
        update(&ann, id, list("finished", "done")).await,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let both = json!({"text": "x", "steps": list("now", "wait"), "ask": [{"question": "q"}]});
    assert_eq!(
        t.call("POST", "/api/send", Some(&ann), Some(both)).await.0,
        StatusCode::BAD_REQUEST
    );
    let owner = json!({"text": "x", "steps": list("now", "wait")});
    let uri = format!("/api/rooms/{room}/messages");
    assert_eq!(
        t.call("POST", &uri, Some(&t.admin), Some(owner)).await.0,
        StatusCode::BAD_REQUEST
    );

    let (ct,): (Vec<u8>,) = sqlx::query_as("SELECT form_ct FROM messages WHERE id = ?")
        .bind(id)
        .fetch_one(&t.app.db)
        .await
        .unwrap();
    assert!(!String::from_utf8_lossy(&ct).contains("Collect"));
}

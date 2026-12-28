//! Tests of the web pages: access, forms and the live stream.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use axum::Router;
use http_body_util::BodyExt;
use serde_json::json;
use tower::ServiceExt;

use agentlink::api::{router, ApiState};
use agentlink::ids::{RoomId, UserId};
use agentlink::lang::Look;
use agentlink::oauth::SignIn;
use agentlink::service::{App, Joined, NewMsg, NewRoom};
use agentlink::{crypto, db};

struct T {
    app: Arc<App>,
    router: Router,
    cookie: String,
}

/// The account that is there from the start.
fn admin() -> UserId {
    UserId::from(1)
}

async fn setup() -> T {
    let pool = db::connect("sqlite::memory:").await.unwrap();
    let app = Arc::new(App::new(pool, crypto::random_bytes::<32>()));
    app.ensure_admin(Some("admin-pass".into())).await.unwrap();
    let cookie = format!(
        "agentlink_session={}",
        app.login("admin-pass").await.unwrap()
    );
    let router = router(ApiState {
        app: app.clone(),
        public_url: Some("http://chat.test".into()),
        lang: Look::default().lang,
        landing: true,
        behind_proxy: true,
        sign_in: Arc::new(SignIn::off()),
    });
    T {
        app,
        router,
        cookie,
    }
}

async fn text(res: Response) -> String {
    String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap()
}

fn location(res: &Response) -> &str {
    res.headers()["location"].to_str().unwrap()
}

impl T {
    async fn get(&self, uri: &str, cookie: &str) -> Response {
        let req = Request::builder()
            .uri(uri)
            .header("Cookie", cookie)
            .body(Body::empty())
            .unwrap();
        self.router.clone().oneshot(req).await.unwrap()
    }

    async fn post(&self, uri: &str, cookie: &str, origin: &str, body: &str) -> Response {
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header("Cookie", cookie)
            .header("Host", "chat.test")
            .header("Origin", origin)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(Body::from(body.to_string()))
            .unwrap();
        self.router.clone().oneshot(req).await.unwrap()
    }

    /// Sends a message the way the page script does.
    async fn write(&self, page: &str, msg: serde_json::Value) -> StatusCode {
        self.write_json(&format!("{page}/send"), &msg.to_string())
            .await
    }

    async fn write_json(&self, uri: &str, body: &str) -> StatusCode {
        let req = Request::builder()
            .method("POST")
            .uri(uri)
            .header("Cookie", &self.cookie)
            .header("Content-Type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        self.router.clone().oneshot(req).await.unwrap().status()
    }

    async fn submit(&self, uri: &str, body: &str) -> Response {
        self.post(uri, &self.cookie, "http://chat.test", body).await
    }

    async fn room(&self, delete_on_close: bool) -> (RoomId, Joined, Joined) {
        let new = NewRoom {
            name: "Orders".into(),
            seats: 2,
            idle_minutes: 7 * 1440,
            delete_on_close,
        };
        let (id, code) = self.app.create_room(admin(), new).await.unwrap();
        let a = self.app.join(&code, "marat-win", "").await.unwrap();
        let b = self.app.join(&code, "olga-mac", "").await.unwrap();
        (id, a, b)
    }

    async fn say(&self, who: &Joined, what: &str) {
        let ctx = self.app.auth_participant(&who.token).await.unwrap();
        self.app
            .send(
                &ctx,
                &NewMsg {
                    text: what.into(),
                    ..NewMsg::default()
                },
            )
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn sign_in_and_out() {
    let t = setup().await;
    assert_eq!(location(&t.get("/chat", "").await), "/chat/login");
    assert_eq!(
        location(&t.get("/chat/c/abc", "").await),
        "/chat/login?next=/chat/c/abc"
    );

    let bad = t
        .post("/chat/login", "", "http://chat.test", "password=nope")
        .await;
    assert_eq!(bad.status(), StatusCode::UNAUTHORIZED);

    let ok = t
        .post(
            "/chat/login",
            "",
            "http://chat.test",
            "password=admin-pass&next=/chat/c/abc",
        )
        .await;
    assert_eq!(location(&ok), "/chat/c/abc");
    let set = ok.headers()["set-cookie"].to_str().unwrap().to_string();
    assert!(set.contains("HttpOnly") && set.contains("SameSite=Lax"));
    let cookie = set.split(';').next().unwrap().to_string();
    assert_eq!(t.get("/chat", &cookie).await.status(), StatusCode::OK);

    // The return address cannot lead to another site.
    let away = t
        .post(
            "/chat/login",
            "",
            "http://chat.test",
            "password=admin-pass&next=//evil.test",
        )
        .await;
    assert_eq!(location(&away), "/chat");

    t.post("/chat/logout", &cookie, "http://chat.test", "")
        .await;
    assert_eq!(location(&t.get("/chat", &cookie).await), "/chat/login");
}

#[tokio::test]
async fn owner_runs_a_chat_from_the_page() {
    let t = setup().await;
    let made = t
        .submit("/chat/c", "name=Orders+%3Cb%3E&seats=2&idle_minutes=5")
        .await;
    assert_eq!(made.status(), StatusCode::SEE_OTHER);
    let page = location(&made).to_string();
    let id = RoomId::from(page.trim_start_matches("/chat/c/").to_string());

    let html = text(t.get(&page, &t.cookie).await).await;
    let code = t.app.room_detail(admin(), &id).await.unwrap().code.unwrap();
    assert!(html.contains(&code), "a new chat shows its invite line");
    assert!(!html.contains("Orders <b>"), "the name is escaped");
    assert!(html.contains("closes by itself after 5 minutes without messages"));

    let one = t.app.join(&code, "one", "linux").await.unwrap();
    assert_eq!(
        t.write(&page, serde_json::json!({"text": "hello"})).await,
        StatusCode::NO_CONTENT
    );
    t.submit(&format!("{page}/seats"), "").await;
    assert_eq!(t.app.room_detail(admin(), &id).await.unwrap().info.seats, 3);
    t.submit(
        &format!("{page}/kick"),
        &format!("participant={}", one.members[0].id),
    )
    .await;
    assert!(t.app.auth_participant(&one.token).await.is_err());

    t.submit(&format!("{page}/close"), "").await;
    let html = text(t.get(&page, &t.cookie).await).await;
    assert!(
        html.contains("hello") && html.contains("This is the archive") && !html.contains(&code)
    );
    assert_eq!(
        location(&t.submit(&format!("{page}/delete"), "").await),
        "/chat"
    );
    assert_eq!(
        t.get(&page, &t.cookie).await.status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn bad_new_chat_keeps_what_was_typed() {
    let t = setup().await;
    let res = t
        .submit("/chat/c", "name=Orders&seats=99&idle_minutes=30")
        .await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let html = text(res).await;
    assert!(html.contains("data-show") && html.contains("value=\"Orders\""));
    assert!(html.contains("<option value=\"30\" selected>"));
}

#[tokio::test]
async fn forms_from_other_sites_are_refused() {
    let t = setup().await;
    let (id, ..) = t.room(false).await;
    for origin in ["http://evil.test", "null"] {
        let res = t
            .post(&format!("/chat/c/{id}/close"), &t.cookie, origin, "")
            .await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }
    assert_eq!(
        t.app.room_detail(admin(), &id).await.unwrap().info.status,
        "active"
    );
}

#[tokio::test]
async fn owner_pages_need_a_session() {
    let t = setup().await;
    let (id, a, _) = t.room(false).await;
    for cookie in [
        "",
        "agentlink_session=alu_00",
        &format!("agentlink_session={}", a.token),
    ] {
        assert_eq!(
            t.get(&format!("/chat/c/{id}"), cookie).await.status(),
            StatusCode::SEE_OTHER
        );
        assert_eq!(
            t.get(&format!("/chat/c/{id}/older?before=99"), cookie)
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        t.post(
            &format!("/chat/c/{id}/close"),
            cookie,
            "http://chat.test",
            "",
        )
        .await;
        let stream = text(t.get(&format!("/chat/events?room={id}"), cookie).await).await;
        assert!(stream.contains("event: reload") && !stream.contains("event: messages"));
    }
    assert_eq!(
        t.app.room_detail(admin(), &id).await.unwrap().info.status,
        "active"
    );
}

#[tokio::test]
async fn watcher_sees_the_chat_until_the_agent_leaves() {
    let t = setup().await;
    let (_, a, b) = t.room(false).await;
    t.say(&b, "the **answer** is <script>x</script>").await;
    let link = format!("/chat/w/{}", a.view_token);

    let html = text(t.get(&link, "").await).await;
    assert!(html.contains("<strong>answer</strong>") && !html.contains("<script>x"));
    let code = t
        .app
        .room_detail(admin(), &a.room_id)
        .await
        .unwrap()
        .code
        .unwrap();
    assert!(
        !html.contains(&code),
        "the invite code is for the owner only"
    );

    // The agent's own token is not a watch link and the other way round.
    assert_eq!(
        t.get(&format!("/chat/w/{}", a.token), "").await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(t.app.auth_participant(&a.view_token).await.is_err());

    // The link only shows: it cannot remove the agent or end the chat.
    for act in ["leave", "close"] {
        assert_eq!(
            t.post(&format!("{link}/{act}"), "", "http://chat.test", "")
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        assert!(!html.contains(&format!("{link}/{act}")));
    }
    let ctx = t.app.auth_participant(&a.token).await.unwrap();
    t.app.leave(&ctx).await.unwrap();
    assert_eq!(t.get(&link, "").await.status(), StatusCode::FORBIDDEN);
    assert!(t.app.auth_participant(&a.token).await.is_err());
    assert!(
        t.app.auth_participant(&b.token).await.is_ok(),
        "the other agent stays"
    );

    t.app
        .owner_close(admin(), "admin", &b.room_id)
        .await
        .unwrap();
    assert_eq!(
        t.get(&format!("/chat/w/{}", b.view_token), "")
            .await
            .status(),
        StatusCode::GONE
    );
}

/// Reads the stream until `needle` shows up.
async fn until(body: &mut Body, needle: &str) -> String {
    let mut seen = String::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !seen.contains(needle) {
            let frame = body.frame().await.expect("stream ended").unwrap();
            seen.push_str(std::str::from_utf8(frame.data_ref().unwrap()).unwrap());
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no '{needle}' in: {seen}"));
    seen
}

#[tokio::test]
async fn live_stream_delivers_and_resumes() {
    let t = setup().await;
    let (id, a, _) = t.room(false).await;
    let mut owner = t
        .get(&format!("/chat/events?room={id}&after=2"), &t.cookie)
        .await
        .into_body();
    let mut watcher = t
        .get(&format!("/chat/w/{}/events?after=2", a.view_token), "")
        .await
        .into_body();
    // Every page learns which version of itself the server has.
    until(
        &mut watcher,
        &format!("event: version\ndata: {}\n", agentlink::ui::asset_version()),
    )
    .await;
    until(&mut owner, "event: members").await;
    until(&mut watcher, "event: members").await;

    t.say(&a, "first").await;
    let got = until(&mut owner, "first").await;
    assert!(
        !got.contains("joined the chat"),
        "already shown messages are not repeated"
    );
    until(&mut watcher, "first").await;

    // A reconnecting browser reports the last message it has.
    t.say(&a, "second").await;
    let req = Request::builder()
        .uri(format!("/chat/events?room={id}&after=2"))
        .header("Cookie", &t.cookie)
        .header("Last-Event-ID", "3")
        .body(Body::empty())
        .unwrap();
    let mut again = t.router.clone().oneshot(req).await.unwrap().into_body();
    let got = until(&mut again, "second").await;
    assert!(!got.contains("first"));

    t.submit(&format!("/chat/c/{id}/close"), "").await;
    until(&mut owner, "event: reload").await;
    until(&mut watcher, "event: reload").await;
}

#[tokio::test]
async fn long_chats_open_at_the_end_and_page_back() {
    let t = setup().await;
    let (id, a, _) = t.room(false).await;
    for i in 0..250 {
        t.say(&a, &format!("msg-{i}.")).await;
    }
    let html = text(t.get(&format!("/chat/c/{id}"), &t.cookie).await).await;
    assert!(html.contains("msg-249.") && html.contains("msg-50.") && !html.contains("msg-49."));
    let before = html
        .split("data-before=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let older = text(
        t.get(&format!("/chat/c/{id}/older?before={before}"), &t.cookie)
            .await,
    )
    .await;
    assert!(older.contains("msg-49.") && older.contains("msg-0.") && !older.contains("msg-50."));
    assert!(older.contains("\"older\":null"));
}

/// The page reloads as soon as it hears about the change, which drops the very
/// request that caused it. The rest of the work must still be done.
#[tokio::test]
async fn leaving_finishes_even_if_the_browser_hangs_up() {
    let t = setup().await;
    let (id, a, b) = t.room(false).await;
    let ctx = t.app.auth_participant(&b.token).await.unwrap();
    t.app.leave(&ctx).await.unwrap();

    let mut changes = t.app.subscribe();
    let req = Request::builder()
        .method("POST")
        .uri("/api/leave")
        .header("Authorization", format!("Bearer {}", a.token))
        .body(Body::empty())
        .unwrap();
    // Checked in order, so the request is dropped at its first pause after the
    // news goes out.
    tokio::select! {
        biased;
        news = changes.recv() => { news.unwrap(); }
        _ = t.router.clone().oneshot(req) => panic!("the request was meant to be cut off"),
    }

    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        t.app.room_detail(admin(), &id).await.unwrap().info.status,
        "closed"
    );
}

#[tokio::test]
async fn password_guessing_is_cut_off_per_address() {
    let t = setup().await;
    let try_from = |forwarded: &'static str, password: &'static str| {
        let req = Request::builder()
            .method("POST")
            .uri("/chat/login")
            .header("X-Forwarded-For", forwarded)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("password={password}")))
            .unwrap();
        t.router.clone().oneshot(req)
    };
    for _ in 0..agentlink::service::LOGIN_TRIES {
        assert_eq!(
            try_from("10.0.0.1", "nope").await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
    // Even the right password waits now, and a made-up first entry is no way out.
    assert_eq!(
        try_from("10.0.0.1", "admin-pass").await.unwrap().status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        try_from("1.2.3.4, 10.0.0.1", "admin-pass")
            .await
            .unwrap()
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    // Others are not affected.
    assert_eq!(
        try_from("10.0.0.2", "admin-pass").await.unwrap().status(),
        StatusCode::SEE_OTHER
    );
}

#[tokio::test]
async fn password_reset_signs_out_and_keeps_chats() {
    let t = setup().await;
    let (id, a, _) = t.room(false).await;
    let new = t.app.reset_password(None).await.unwrap();
    assert_eq!(location(&t.get("/chat", &t.cookie).await), "/chat/login");
    assert!(t.app.login("admin-pass").await.is_err());
    assert!(t.app.login(&new).await.is_ok());
    assert!(
        t.app.room_detail(admin(), &id).await.is_ok()
            && t.app.auth_participant(&a.token).await.is_ok()
    );
}

impl T {
    /// Uploads a file on the page of a chat and sends it; returns its id.
    async fn send_file(&self, page: &str, name: &str, body: &[u8]) -> String {
        let req = Request::builder()
            .method("POST")
            .uri(format!("{page}/files?name={name}"))
            .header("Cookie", &self.cookie)
            .body(Body::from(body.to_vec()))
            .unwrap();
        let res = self.router.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let file: serde_json::Value = serde_json::from_str(&text(res).await).unwrap();
        let id = file["id"].as_str().unwrap().to_string();
        assert_eq!(
            self.write(page, serde_json::json!({"files": [id]})).await,
            StatusCode::NO_CONTENT
        );
        id
    }
}

fn header<'a>(res: &'a Response, name: &str) -> &'a str {
    res.headers().get(name).map_or("", |v| v.to_str().unwrap())
}

#[tokio::test]
async fn page_shows_recipients_and_quotes() {
    let t = setup().await;
    let (id, a, _) = t.room(false).await;
    let page = format!("/chat/c/{id}");
    t.say(&a, "Which port <b>?").await;
    let first = t
        .app
        .owner_messages(admin(), &id, 0)
        .await
        .unwrap()
        .last()
        .unwrap()
        .id;
    let msg = serde_json::json!({"text": "hey @olga-mac", "to": ["olga-mac", "marat-win"], "reply_to": first});
    assert_eq!(t.write(&page, msg).await, StatusCode::NO_CONTENT);

    for (uri, cookie) in [
        (page, t.cookie.as_str()),
        (format!("/chat/w/{}", a.view_token), ""),
    ] {
        let html = text(t.get(&uri, cookie).await).await;
        assert!(html.contains("<b class=\"at c1\">@olga-mac</b>"), "{html}");
        // Only the one the text does not name is added on top.
        assert!(
            html.contains("</span> marat-win</span>") && !html.contains("</span> olga-mac</span>")
        );
        assert!(
            html.contains(&format!(
                "href=\"#m{first}\"><b>marat-win</b> Which port &#60;b&#62;?"
            )),
            "{html}"
        );
    }
}

#[tokio::test]
async fn files_open_without_giving_anything_away() {
    let t = setup().await;
    let (id, a, _) = t.room(false).await;
    let page = format!("/chat/c/{id}");
    let watch = format!("/chat/w/{}", a.view_token);
    let png = t
        .send_file(&page, "shot.png", b"\x89PNG\r\n\x1a\n....")
        .await;
    let html = t
        .send_file(
            &page,
            "%22mock%22.html",
            b"<script>steal(location)</script>",
        )
        .await;

    let body = text(t.get(&page, &t.cookie).await).await;
    assert!(
        body.contains(&format!("<img src=\"{page}/files/{png}\""))
            && body.contains(&format!("{page}/files/{html}?open=1"))
    );
    assert!(text(t.get(&watch, "").await)
        .await
        .contains(&format!("<img src=\"{watch}/files/{png}\"")));

    let res = t
        .get(&format!("{page}/files/{png}?open=1"), &t.cookie)
        .await;
    assert_eq!(header(&res, "content-type"), "image/png");
    assert!(header(&res, "content-disposition").starts_with("inline"));

    // Without asking to open it, a page is only ever a download.
    let res = t.get(&format!("{page}/files/{html}"), &t.cookie).await;
    assert_eq!(
        header(&res, "content-disposition"),
        "attachment; filename=\"_mock_.html\"; filename*=UTF-8''%22mock%22.html"
    );
    assert!(header(&res, "content-security-policy").ends_with("sandbox"));

    // Opened, it gets an address without the watch token, no cookies, no network.
    let res = t.get(&format!("{watch}/files/{html}?open=1"), "").await;
    let view = location(&res).to_string();
    assert!(view.starts_with("/chat/view/") && !view.contains(&a.view_token));
    let res = t.get(&view, "").await;
    let policy = header(&res, "content-security-policy");
    assert!(
        policy.starts_with("sandbox allow-scripts; default-src 'none'")
            && !policy.contains("allow-same-origin")
    );
    assert_eq!(header(&res, "x-content-type-options"), "nosniff");
    assert!(text(res).await.contains("steal"));

    // The key fits this one file only.
    let key = view.rsplit('/').next().unwrap();
    for bad in [
        format!("/chat/view/{id}/{png}/{key}"),
        format!("/chat/view/{id}/{html}/{}", "0".repeat(64)),
    ] {
        assert_eq!(t.get(&bad, "").await.status(), StatusCode::NOT_FOUND);
    }
    assert!(location(&t.get(&format!("{page}/files/{png}"), "").await).starts_with("/chat/login"));

    let ctx = t.app.auth_participant(&a.token).await.unwrap();
    t.app.leave(&ctx).await.unwrap();
    assert_eq!(
        t.get(&format!("{watch}/files/{png}"), "").await.status(),
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn uploads_from_other_sites_are_refused() {
    let t = setup().await;
    let (id, ..) = t.room(false).await;
    let res = t
        .post(
            &format!("/chat/c/{id}/files?name=x"),
            &t.cookie,
            "http://evil.test",
            "x",
        )
        .await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn unread_messages_are_counted_until_the_owner_sees_them() {
    let t = setup().await;
    let (id, a, _) = t.room(false).await;
    let unread = || async { t.app.room_detail(admin(), &id).await.unwrap().info.unread };
    assert_eq!(unread().await, 0, "joining is not a message");
    t.say(&a, "one").await;
    t.say(&a, "two").await;
    t.write(
        &format!("/chat/c/{id}"),
        serde_json::json!({"text": "mine"}),
    )
    .await;
    assert_eq!(unread().await, 2, "own messages do not count");
    assert!(text(t.get("/chat", &t.cookie).await)
        .await
        .contains("Unread: 2"));

    let read = |cookie: String, last: i64| {
        let req = Request::builder()
            .method("POST")
            .uri(format!("/chat/c/{id}/read"))
            .header("Cookie", cookie)
            .header("Content-Type", "application/json")
            .body(Body::from(format!("{{\"last\":{last}}}")))
            .unwrap();
        let router = t.router.clone();
        async move { router.oneshot(req).await.unwrap().status() }
    };
    let ids: Vec<i64> = t
        .app
        .owner_messages(admin(), &id, 0)
        .await
        .unwrap()
        .iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(read(String::new(), ids[4]).await, StatusCode::UNAUTHORIZED);
    // A number from nowhere does not hide messages that are yet to come.
    read(t.cookie.clone(), 1_000_000).await;
    assert_eq!(unread().await, 2);
    assert_eq!(read(t.cookie.clone(), ids[2]).await, StatusCode::NO_CONTENT);
    assert_eq!(unread().await, 1);
    read(t.cookie.clone(), ids[4]).await;
    read(t.cookie.clone(), ids[2]).await;
    assert_eq!(unread().await, 0, "the mark never moves back");

    // From the list of chats everything can be marked at once.
    t.say(&a, "three").await;
    assert_eq!(unread().await, 1);
    t.write_json(&format!("/chat/c/{id}/read"), "{}").await;
    assert_eq!(unread().await, 0);
}

#[tokio::test]
async fn news_of_every_chat_reach_the_owner_and_nobody_else() {
    let t = setup().await;
    let (id, a, _) = t.room(false).await;
    let (other, b, _) = t.room(false).await;
    t.say(&a, "old").await;
    let mark = t.app.news_mark().await.unwrap();
    // The page is about one chat, the message is in the other.
    let mut owner = t
        .get(
            &format!("/chat/events?room={id}&after={mark}&news={mark}"),
            &t.cookie,
        )
        .await
        .into_body();
    let mut watcher = t
        .get(&format!("/chat/w/{}/events?after={mark}", a.view_token), "")
        .await
        .into_body();
    until(&mut owner, "event: members").await;

    t.write(
        &format!("/chat/c/{other}"),
        serde_json::json!({"text": "mine"}),
    )
    .await;
    let ctx = t.app.auth_participant(&b.token).await.unwrap();
    let msg = NewMsg {
        text: "**Which** `port`?".into(),
        to: Some(vec!["admin".into()]),
        ..NewMsg::default()
    };
    t.app.send(&ctx, &msg).await.unwrap();
    let got = until(&mut owner, "}]").await;
    assert!(
        got.contains("\"text\":\"Which port?\"") && got.contains("\"to_me\":true"),
        "{got}"
    );
    assert!(
        got.contains(&format!("\"room\":\"{other}\""))
            && !got.contains("mine")
            && !got.contains("old")
    );

    t.app.leave(&ctx).await.unwrap();
    let got = until(&mut owner, "}]").await;
    assert!(
        got.contains("marat-win left the chat") && got.contains("\"kind\":\"system\""),
        "{got}"
    );

    // The page of a watcher learns nothing about other chats.
    t.say(&a, "last").await;
    let got = until(&mut watcher, "last").await;
    assert!(!got.contains("news") && !got.contains("port"));
}

#[tokio::test]
async fn sign_in_runs_out_on_the_server() {
    let t = setup().await;
    assert_eq!(t.get("/chat", &t.cookie).await.status(), StatusCode::OK);
    sqlx::query("UPDATE api_tokens SET created_at = created_at - ?")
        .bind(agentlink::service::SESSION_SECS)
        .execute(&t.app.db)
        .await
        .unwrap();
    assert_eq!(location(&t.get("/chat", &t.cookie).await), "/chat/login");
    t.app.sweep_idle().await.unwrap();
    let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM api_tokens")
        .fetch_one(&t.app.db)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn a_stranger_cannot_make_the_server_read_a_file() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let t = setup().await;
    let (id, ..) = t.room(false).await;
    for uri in [
        "/api/files?name=x".to_string(),
        format!("/chat/c/{id}/files?name=x"),
    ] {
        let touched = Arc::new(AtomicBool::new(false));
        let flag = touched.clone();
        let body = Body::from_stream(async_stream::stream! {
            flag.store(true, Ordering::SeqCst);
            yield Ok::<_, std::io::Error>("x");
        });
        let req = Request::builder()
            .method("POST")
            .uri(&uri)
            .header("Authorization", "Bearer alp_nope")
            .body(body)
            .unwrap();
        let res = t.router.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        assert!(!touched.load(Ordering::SeqCst), "{uri} was read");
    }
}

#[tokio::test]
async fn own_messages_and_pictures_are_marked_for_the_page() {
    let t = setup().await;
    let (id, a, _) = t.room(false).await;
    let ctx = t.app.auth_participant(&a.token).await.unwrap();
    let shot = t
        .app
        .agent_add_file(&ctx, "form.png", b"\x89PNG\r\n\x1a\n0000")
        .await
        .unwrap();
    let msg = NewMsg {
        text: "look".into(),
        files: vec![shot.id.clone()],
        ..NewMsg::default()
    };
    t.app.send(&ctx, &msg).await.unwrap();
    t.write(
        &format!("/chat/c/{id}"),
        serde_json::json!({"text": "thanks"}),
    )
    .await;

    let own = text(t.get(&format!("/chat/c/{id}"), &t.cookie).await).await;
    let watch = text(t.get(&format!("/chat/w/{}", a.view_token), "").await).await;
    for html in [&own, &watch] {
        assert!(html.contains("id=\"viewer\"") && html.contains(" human\""));
        // The picture comes first, its caption below it.
        assert!(html.find("class=\"shot\"").unwrap() < html.find("<p>look</p>").unwrap());
    }
    // The system is guessed from the name; the owner has no picture.
    assert_eq!(
        own.matches("<i class=\"av windows\" aria-hidden=\"true\"></i>")
            .count(),
        1
    );
    assert!(own.contains("<i class=\"av macos off\"") || own.contains("<i class=\"av macos on\""));
    assert!(own.contains(" · macOS</span>"));
    for os in ["windows", "macos", "linux"] {
        assert_eq!(
            t.get(&format!("/static/os-{os}.svg"), "").await.status(),
            StatusCode::OK
        );
    }
    // "You" is only read aloud: the side of the bubble says it already.
    assert!(own.contains("<b class=\"sr\">You</b>"));
    assert!(watch.contains("<b>admin, chat owner</b>"));
}

#[tokio::test]
async fn a_new_agent_takes_the_place_of_another() {
    let t = setup().await;
    let (id, a, b) = t.room(false).await;
    let code = t.app.room_detail(admin(), &id).await.unwrap().code.unwrap();
    let pid = |name: &'static str| {
        let app = t.app.clone();
        let id = id.clone();
        async move {
            app.room_detail(admin(), &id)
                .await
                .unwrap()
                .members
                .iter()
                .find(|m| m.name == name)
                .unwrap()
                .id
        }
    };
    let line = |body: String| {
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        v["line"]
            .as_str()
            .unwrap()
            .split_whitespace()
            .find(|w| w.starts_with(id.as_str()))
            .unwrap()
            .trim_end_matches('.')
            .to_string()
    };
    assert_eq!(
        line(text(t.get(&format!("/chat/c/{id}/invite"), &t.cookie).await).await),
        code
    );
    for path in ["invite", "replace"] {
        assert_ne!(
            t.get(&format!("/chat/c/{id}/{path}"), "").await.status(),
            StatusCode::OK
        );
    }

    let body = format!("participant={}", pid("olga-mac").await);
    let url = format!("/chat/c/{id}/replace");
    assert_eq!(
        t.post(&url, "", "http://chat.test", &body).await.status(),
        StatusCode::UNAUTHORIZED
    );
    let mut page = t
        .get(&format!("/chat/events?room={id}"), &t.cookie)
        .await
        .into_body();
    until(&mut page, &code).await;
    let new = line(text(t.post(&url, &t.cookie, "http://chat.test", &body).await).await);
    assert_ne!(new, code);
    // A page that was open all the time shows the new code, too.
    until(&mut page, &new).await;
    assert!(
        t.app.auth_participant(&b.token).await.is_err()
            && t.app.auth_participant(&a.token).await.is_ok()
    );
    // The one who had to go knows only the old code.
    assert!(t.app.join(&code, "again", "").await.is_err());
    t.app.join(&new, "igor", "").await.unwrap();
    assert!(
        t.app.join(&new, "extra", "").await.is_err(),
        "one place, not more"
    );

    // Now igor stands where olga stood: she is not in the list, nor can her place be given away twice.
    let page = text(t.get(&format!("/chat/c/{id}"), &t.cookie).await).await;
    assert!(page.contains("igor joined in place of olga-mac"));
    assert!(
        page.contains("in place of olga-mac")
            && page.contains("2 of 2 seats taken")
            && page.contains("of 2 online")
    );
    assert!(
        !page.contains(r#"data-name="olga-mac" data-status"#) && !page.contains("data-replace")
    );
    assert_eq!(
        t.post(&url, &t.cookie, "http://chat.test", &body)
            .await
            .status(),
        StatusCode::CONFLICT
    );

    // It works as well for a place somebody has lost before.
    let body = format!("participant={}", pid("igor").await);
    t.submit(&format!("/chat/c/{id}/kick"), &body).await;
    assert!(text(t.get(&format!("/chat/c/{id}"), &t.cookie).await)
        .await
        .contains("data-replace"));
    t.post(&url, &t.cookie, "http://chat.test", &body).await;
    let page = text(t.get(&format!("/chat/c/{id}"), &t.cookie).await).await;
    assert!(page.contains("A free seat for an agent") && page.contains("1 of 2 seats taken"));
    // Asking again only changes the code.
    let newer = line(text(t.post(&url, &t.cookie, "http://chat.test", &body).await).await);
    t.app.join(&newer, "vera", "").await.unwrap();
    // Those who only watch never learn the code.
    let mut watcher = t
        .get(&format!("/chat/w/{}/events", a.view_token), "")
        .await
        .into_body();
    let seen = until(&mut watcher, "event: messages").await;
    assert!(!seen.contains("event: line\n") && !seen.contains(&newer));
    assert_eq!(
        t.post(&url, &t.cookie, "http://chat.test", "participant=999")
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn chats_live_in_groups() {
    let t = setup().await;
    let (id, ..) = t.room(false).await;
    assert!(
        text(t.get("/chat", &t.cookie).await)
            .await
            .contains("<h2>Active</h2>"),
        "no groups, no headings of them"
    );

    let url = format!("/chat/c/{id}/group");
    assert_eq!(
        t.submit(
            &url,
            "group=new&name=%D0%9C%D0%B0%D0%B3%D0%B0%D0%B7%D0%B8%D0%BD"
        )
        .await
        .status(),
        StatusCode::NO_CONTENT
    );
    let page = text(t.get(&format!("/chat/c/{id}"), &t.cookie).await).await;
    assert!(page.contains(r#"data-name="Магазин""#) && page.contains(r#"id="in-group">Магазин<"#));
    assert!(!page.contains("No group</b>"), "nothing is outside");
    let g = t.app.groups(admin()).await.unwrap()[0].id;

    // The same name in other letters is the same group; a new chat can start in it.
    let made = t.submit("/chat/c", "name=Two&seats=2&idle_minutes=5&group=new&group_name=%D0%BC%D0%90%D0%93%D0%B0%D0%B7%D0%B8%D0%BD").await;
    assert_eq!(made.status(), StatusCode::SEE_OTHER);
    assert_eq!(t.app.groups(admin()).await.unwrap().len(), 1);
    assert!(t
        .app
        .list_rooms(admin())
        .await
        .unwrap()
        .iter()
        .all(|r| r.group == Some(g)));

    assert_eq!(
        t.submit(&url, "group=new&name=Game").await.status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        t.submit(&format!("/chat/groups/{g}/rename"), "name=GAME")
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        t.submit(&format!("/chat/groups/{g}/rename"), "name=Shop")
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        t.submit(&url, "group=new&name=+").await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        t.submit(&url, "group=999").await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        t.submit(&url, "group=0").await.status(),
        StatusCode::NO_CONTENT
    );
    assert!(text(t.get("/chat", &t.cookie).await)
        .await
        .contains("No group</b>"));

    // Without a group a chat is still there.
    assert_eq!(
        t.submit(&format!("/chat/groups/{g}/delete"), "")
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(t.app.list_rooms(admin()).await.unwrap().len(), 2);
    for path in [
        url,
        format!("/chat/groups/{g}/rename"),
        format!("/chat/groups/{g}/delete"),
    ] {
        assert_eq!(
            t.post(&path, "", "http://chat.test", "name=x")
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
    }
    let (name,): (Vec<u8>,) = sqlx::query_as("SELECT name_ct FROM room_groups")
        .fetch_one(&t.app.db)
        .await
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&name).contains("Game"),
        "names of groups are encrypted"
    );
}

#[tokio::test]
async fn agents_get_the_rules_and_every_change_of_them() {
    let t = setup().await;
    let (id, a, _) = t.room(false).await;
    let (other, c, _) = t.room(false).await;
    assert!(a.rules.is_empty());
    let read = |who: String| {
        let app = t.app.clone();
        async move {
            let ctx = app.auth_participant(&who).await.unwrap();
            app.read(&ctx, 0)
                .await
                .unwrap()
                .into_iter()
                .map(|m| m.text)
                .filter(|m| m.contains("rules"))
                .collect::<Vec<_>>()
        }
    };

    t.submit(&format!("/chat/c/{id}/group"), "group=new&name=Shop")
        .await;
    let g = t.app.groups(admin()).await.unwrap()[0].id;
    let body = serde_json::json!({"all": "Be brief", "group": {"id": g, "text": "Money in cents"}, "room": {"id": id, "text": "Olga decides"}});
    assert_eq!(
        t.write_json("/chat/rules", &body.to_string()).await,
        StatusCode::NO_CONTENT
    );
    let got = read(a.token.clone()).await;
    assert_eq!(got.len(), 1, "one notice for one change: {got:?}");
    assert!(["Be brief", "Money in cents", "Olga decides"]
        .iter()
        .all(|r| got[0].contains(r)));
    let got = read(c.token.clone()).await;
    assert!(got.len() == 1 && got[0].contains("Be brief") && !got[0].contains("cents"));

    // Saving the same again tells nobody; moving a chat changes its rules.
    assert_eq!(
        t.write_json("/chat/rules", &body.to_string()).await,
        StatusCode::NO_CONTENT
    );
    assert!(read(a.token.clone()).await.is_empty());
    t.submit(&format!("/chat/c/{other}/group"), &format!("group={g}"))
        .await;
    assert!(read(c.token.clone()).await[0].contains("Money in cents"));
    t.submit(&format!("/chat/groups/{g}/delete"), "").await;
    assert!(!read(c.token.clone()).await[0].contains("Money in cents"));

    let shown: serde_json::Value = serde_json::from_str(
        &text(t.get(&format!("/chat/rules?room={id}"), &t.cookie).await).await,
    )
    .unwrap();
    assert_eq!(
        (&shown["all"], &shown["group"], &shown["room"]["text"]),
        (
            &"Be brief".into(),
            &serde_json::Value::Null,
            &"Olga decides".into()
        )
    );
    assert_ne!(t.get("/chat/rules", "").await.status(), StatusCode::OK);
    let page = text(t.get(&format!("/chat/c/{id}"), &t.cookie).await).await;
    assert!(page.contains("The rules for agents have changed"));

    // Who comes later gets them at once.
    t.app.set_seats(admin(), &id, 3).await.unwrap();
    let code = t.app.room_detail(admin(), &id).await.unwrap().code.unwrap();
    assert!(t
        .app
        .join(&code, "late", "")
        .await
        .unwrap()
        .rules
        .contains("Olga decides"));

    let long = serde_json::json!({"all": "x".repeat(4001)}).to_string();
    assert_eq!(
        t.write_json("/chat/rules", &long).await,
        StatusCode::BAD_REQUEST
    );
    t.write_json("/chat/rules", r#"{"all": ""}"#).await;
    assert_eq!(
        read(c.token.clone()).await,
        ["The owner removed the rules of this chat."]
    );
}

#[tokio::test]
async fn search_finds_chats_and_messages() {
    let t = setup().await;
    let (id, a, _) = t.room(false).await;
    t.say(&a, "Счёт на **сумму** 100 <b>").await;
    let find = |q: &'static str| {
        let body = format!(
            "q={}",
            q.bytes().map(|b| format!("%{b:02X}")).collect::<String>()
        );
        async {
            text(
                t.post("/chat/search", &t.cookie, "http://chat.test", &{ body })
                    .await,
            )
            .await
        }
    };
    let html = find("счет на СУММУ").await;
    assert!(
        html.contains("<mark>Счёт на сумму</mark>") && html.contains(&format!("/chat/c/{id}?at=")),
        "{html}"
    );
    assert!(
        html.contains("&#60;b&#62;") || html.contains("&lt;b&gt;"),
        "texts are escaped: {html}"
    );
    assert!(find("orde").await.contains("<mark>Orde</mark>rs"));
    assert!(
        find("marat-win joined").await.contains("Nothing found"),
        "notices are not searched"
    );
    assert!(find("a").await.contains("at least two letters"));
    assert_eq!(
        t.post("/chat/search", "", "http://chat.test", "q=orders")
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // An old message is on the page together with everything after it.
    for n in 0..240 {
        t.say(&a, &format!("line {n}.")).await;
    }
    let page = text(t.get(&format!("/chat/c/{id}"), &t.cookie).await).await;
    assert!(!page.contains("line 20."));
    let html = find("line 35.").await;
    let at = html
        .split("?at=")
        .nth(1)
        .unwrap()
        .split('#')
        .next()
        .unwrap()
        .to_string();
    let page = text(t.get(&format!("/chat/c/{id}?at={at}"), &t.cookie).await).await;
    assert!(page.contains("line 20.") && page.contains("line 239.") && !page.contains("line 2.<"));
    assert!(page.contains(r#"id="older""#));
}

#[tokio::test]
async fn an_agent_that_has_read_a_message_is_shown_as_busy() {
    let t = setup().await;
    let (id, a, b) = t.room(false).await;
    let page = || async { text(t.get(&format!("/chat/c/{id}"), &t.cookie).await).await };
    let say = |text: &str| NewMsg {
        text: text.into(),
        ..NewMsg::default()
    };
    let (marat, olga) = (
        t.app.auth_participant(&a.token).await.unwrap(),
        t.app.auth_participant(&b.token).await.unwrap(),
    );

    // That somebody has joined is nothing to work on.
    t.app.read(&marat, 0).await.unwrap();
    t.app.read(&olga, 0).await.unwrap();
    assert!(!page().await.contains("one working"));

    t.app
        .send(&marat, &say("Is the export ready?"))
        .await
        .unwrap();
    assert!(
        !page().await.contains("one working"),
        "nobody has read it yet"
    );
    assert_eq!(t.app.read(&olga, 0).await.unwrap().len(), 1);
    let html = page().await;
    assert!(html.contains("both online, one working") && html.contains("working, read just now"));
    assert!(html.contains("<b>olga-mac</b> read just now, <span>working"));
    let watch = text(t.get(&format!("/chat/w/{}", a.view_token), "").await).await;
    assert!(watch.contains("<b>olga-mac</b> read just now, <span>working"));

    // Longer than the time an agent may be silent otherwise, but not forever.
    let seen = |ago: i64| {
        let db = t.app.db.clone();
        async move {
            sqlx::query(
                "UPDATE participants SET last_seen_at = ?1, taken_at = ?1 WHERE name = 'olga-mac'",
            )
            .bind(agentlink::service::now() - ago)
            .execute(&db)
            .await
            .unwrap();
        }
    };
    seen(130).await;
    assert!(page()
        .await
        .contains("<b>olga-mac</b> read 2 min ago, <span>working"));
    seen(400).await;
    let html = page().await;
    assert!(!html.contains("one working") && html.contains("offline since <time"));

    // The line goes with the answer, the rest when it waits again.
    seen(0).await;
    t.app.send(&olga, &say("Nearly.")).await.unwrap();
    let html = page().await;
    assert!(html.contains("one working") && !html.contains("</b> read "));
    let waiting = tokio::time::timeout(Duration::from_millis(200), t.app.read(&olga, 30)).await;
    assert!(waiting.is_err());
    assert!(!page().await.contains("one working"));

    // An archive has nobody at work.
    t.app.read(&marat, 0).await.unwrap();
    assert!(page().await.contains("one working"));
    t.app.owner_close(admin(), "admin", &id).await.unwrap();
    assert!(!page().await.contains("one working"));
}

#[tokio::test]
async fn the_owner_learns_that_an_agent_went_silent() {
    let t = setup().await;
    let (id, a, b) = t.room(false).await;
    let seen = |ago: i64| {
        let db = t.app.db.clone();
        async move {
            sqlx::query("UPDATE participants SET last_seen_at = ? WHERE name = 'olga-mac'")
                .bind(agentlink::service::now() - ago)
                .execute(&db)
                .await
                .unwrap();
        }
    };
    let page = || async { text(t.get(&format!("/chat/c/{id}"), &t.cookie).await).await };
    let active_at = t
        .app
        .room_detail(admin(), &id)
        .await
        .unwrap()
        .info
        .last_activity_at;

    seen(720).await;
    t.app
        .sweep_presence(agentlink::service::now())
        .await
        .unwrap();
    assert!(
        !page().await.contains("out of touch"),
        "the service has only just started"
    );
    t.app.sweep_presence(0).await.unwrap();
    t.app.sweep_presence(0).await.unwrap();
    assert_eq!(
        page()
            .await
            .matches("olga-mac has been out of touch for more than 5 minutes")
            .count(),
        1
    );

    // Coming back takes the place of it.
    seen(0).await;
    t.app.sweep_presence(0).await.unwrap();
    let html = page().await;
    assert!(
        html.contains("olga-mac is back after 12 minutes")
            && !html.contains("has been out of touch")
    );
    assert!(html.contains(r#"data-about="olga-mac""#));

    // Nobody else hears of it, and it does not keep a chat open.
    let watch = text(t.get(&format!("/chat/w/{}", a.view_token), "").await).await;
    assert!(!watch.contains("is back after"));
    let ctx = t.app.auth_participant(&b.token).await.unwrap();
    assert!(!t
        .app
        .read(&ctx, 0)
        .await
        .unwrap()
        .iter()
        .any(|m| m.text.contains("back")));
    assert!(!t
        .app
        .history(&ctx, i64::MAX, 50)
        .await
        .unwrap()
        .iter()
        .any(|m| m.text.contains("back")));
    assert_eq!(
        t.app
            .room_detail(admin(), &id)
            .await
            .unwrap()
            .info
            .last_activity_at,
        active_at
    );
}

#[tokio::test]
async fn questions_are_a_form_for_the_owner_only() {
    let t = setup().await;
    let (id, a, _) = t.room(false).await;
    let ctx = t.app.auth_participant(&a.token).await.unwrap();
    let msg: NewMsg = serde_json::from_value(serde_json::json!({"text": "Decide", "ask": [
        {"question": "Which <b>?", "options": ["One", {"text": "Two", "note": "slower"}], "other": true}]}))
    .unwrap();
    let asked = t.app.send(&ctx, &msg).await.unwrap();
    let page = format!("/chat/c/{id}");

    let html = text(t.get(&page, &t.cookie).await).await;
    assert!(
        html.contains("class=\"ask\" data-live")
            && html.contains("<small>slower</small>")
            && html.contains("waits for your answer")
    );
    assert!(
        html.contains(&format!("name=\"q{asked}-0\" value=\"other\""))
            && !html.contains("Which <b>")
    );
    let watch = format!("/chat/w/{}", a.view_token);
    let html = text(t.get(&watch, "").await).await;
    assert!(
        html.contains("<fieldset disabled>") && html.contains("Waits for the chat owner to answer")
    );
    assert!(!html.contains("Answer</button>") && !html.contains("data-asks"));

    let mut live = t
        .get(&format!("/chat/events?room={id}&after={asked}"), &t.cookie)
        .await
        .into_body();
    let got = until(&mut live, "event: lines").await;
    assert!(got.contains(&format!("\\\"open\\\":[{asked}]")), "{got}");
    let answer = serde_json::json!({"reply_to": asked, "answers": [{"other": "Three <i>"}]});
    assert_eq!(t.write(&page, answer.clone()).await, StatusCode::NO_CONTENT);
    let got = until(&mut live, "event: messages").await;
    assert!(got.contains("\\\"open\\\":[]"), "{got}");
    assert_eq!(t.write(&page, answer).await, StatusCode::CONFLICT);

    let html = text(t.get(&page, &t.cookie).await).await;
    assert!(
        html.contains("You answered")
            && !html.contains("class=\"ask\"")
            && html.contains("<dd>Three &#60;i&#62;</dd>")
    );
    assert!(text(t.get(&watch, "").await).await.contains("Answered"));

    // In the archive an open question stays as it was, but cannot be answered.
    t.app.send(&ctx, &msg).await.unwrap();
    t.app.owner_close(admin(), "admin", &id).await.unwrap();
    let html = text(t.get(&page, &t.cookie).await).await;
    assert!(
        html.contains("Left without an answer")
            && html.contains("<fieldset disabled>")
            && !html.contains("waits for your")
    );
}

#[tokio::test]
async fn progress_changes_on_open_pages() {
    use agentlink::steps::{NewStep, State};
    let t = setup().await;
    let (id, a, _) = t.room(false).await;
    let ctx = t.app.auth_participant(&a.token).await.unwrap();
    let list = |state: State| {
        vec![NewStep {
            text: "Collect <b>".into(),
            state,
            note: String::new(),
        }]
    };
    let msg = NewMsg {
        text: "Report".into(),
        steps: list(State::Now),
        ..NewMsg::default()
    };
    let sent = t.app.send(&ctx, &msg).await.unwrap();

    let page = format!("/chat/c/{id}");
    let html = text(t.get(&page, &t.cookie).await).await;
    assert!(
        html.contains("progress live")
            && html.contains("0 of 1 done")
            && !html.contains("Collect <b>")
    );
    let from = html
        .split("data-events=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .replace("&#38;", "&");
    assert!(from.contains("&rev=1"), "{from}");

    let mut owner = t.get(&from, &t.cookie).await.into_body();
    let mut watcher = t
        .get(
            &format!("/chat/w/{}/events?after={sent}&rev=1", a.view_token),
            "",
        )
        .await
        .into_body();
    // Another chat is no business of these pages.
    let (_, other, _) = t.room(false).await;
    let elsewhere = t.app.auth_participant(&other.token).await.unwrap();
    t.app
        .send(
            &elsewhere,
            &NewMsg {
                text: "Secret".into(),
                steps: list(State::Now),
                ..NewMsg::default()
            },
        )
        .await
        .unwrap();
    t.app
        .update_steps(&ctx, sent, &list(State::Done))
        .await
        .unwrap();
    for body in [&mut owner, &mut watcher] {
        let got = until(body, "1 of 1 done").await;
        assert!(
            got.contains("event: changed")
                && !got.contains("event: messages")
                && !got.contains("0 of 1 done"),
            "{got}"
        );
    }

    // Nothing goes on in an archive.
    t.app
        .update_steps(&ctx, sent, &list(State::Now))
        .await
        .unwrap();
    t.app.owner_close(admin(), "admin", &id).await.unwrap();
    let html = text(t.get(&page, &t.cookie).await).await;
    assert!(html.contains("not finished") && !html.contains("progress live"));
}

#[tokio::test]
async fn files_are_shown_by_what_they_are() {
    let t = setup().await;
    let (id, a, _) = t.room(false).await;
    let page = format!("/chat/c/{id}");
    t.send_file(&page, "a.csv", b"day,sum\n1,2\n").await;
    t.send_file(&page, "old.CSV", b"\xc4\xe0\xf2\xe0;1\n").await;
    t.send_file(&page, "fix.patch", b"--- a/x\n+++ b/x\n").await;
    t.send_file(&page, "b.txt", b"day,sum\n").await;
    // A picture stays a picture under any name.
    t.send_file(&page, "c.csv", b"\x89PNG\r\n\x1a\n....").await;
    let html = text(t.get(&page, &t.cookie).await).await;
    let count = |what: &str| html.matches(&format!("data-show=\"{what}\"")).count();
    assert_eq!((count("csv"), count("diff"), count("html")), (2, 1, 0));

    // In the frame the page tells its height, nothing else about it changes.
    let mock = t.send_file(&page, "m.html", b"<p>hi").await;
    let res = t
        .get(
            &format!("/chat/w/{}/files/{mock}?open=1&framed=1", a.view_token),
            "",
        )
        .await;
    let view = location(&res).to_string();
    assert!(view.ends_with("?framed=1"));
    let res = t.get(&view, "").await;
    let policy = header(&res, "content-security-policy");
    assert!(
        policy.starts_with("sandbox allow-scripts; default-src 'none'")
            && policy.ends_with("frame-ancestors 'self'")
    );
    assert!(text(res).await.contains("postMessage"));
    assert_eq!(
        text(t.get(view.split('?').next().unwrap(), "").await).await,
        "<p>hi"
    );
}

// ------------------------------------------------------ people who take part

const HERE: &str = "http://chat.test";

/// The cookie a response sets, as the browser would send it back.
fn cookie_of(res: &Response) -> String {
    header(res, "set-cookie")
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

impl T {
    async fn ask(&self, page: &str, name: &str) -> Response {
        self.post(&format!("{page}/ask"), "", HERE, &format!("name={name}"))
            .await
    }

    async fn write_as(&self, page: &str, cookie: &str, msg: serde_json::Value) -> StatusCode {
        let req = Request::builder()
            .method("POST")
            .uri(format!("{page}/send"))
            .header("Cookie", cookie)
            .header("Content-Type", "application/json")
            .body(Body::from(msg.to_string()))
            .unwrap();
        self.router.clone().oneshot(req).await.unwrap().status()
    }

    async fn decide(&self, room: &RoomId, request: i64, allow: bool) -> StatusCode {
        self.submit(
            &format!("/chat/c/{room}/people"),
            &format!("request={request}&allow={}", allow as i64),
        )
        .await
        .status()
    }

    /// Asks under this name and lets the owner agree; returns the cookie.
    async fn person(&self, room: &RoomId, page: &str, name: &str) -> String {
        let cookie = cookie_of(&self.ask(page, name).await);
        let request = self.app.requests(room).await.unwrap().pop().unwrap().id;
        assert_eq!(
            self.decide(room, request, true).await,
            StatusCode::NO_CONTENT
        );
        cookie
    }
}

#[tokio::test]
async fn a_person_writes_once_the_owner_agrees() {
    let t = setup().await;
    let (id, a, b) = t.room(false).await;
    let page = format!("/chat/w/{}", a.view_token);
    let html = text(t.get(&page, "").await).await;
    assert!(html.contains("Take part") && !html.contains("id=\"composer\""));

    let asked = t.ask(&page, "Anna").await;
    assert_eq!(location(&asked), page);
    let set = header(&asked, "set-cookie").to_string();
    assert!(
        set.contains("HttpOnly")
            && set.contains("SameSite=Lax")
            && set.contains(&format!("Path={page};")),
        "{set}"
    );
    let me = cookie_of(&asked);

    // The code is for the owner and for this browser, not for the agent,
    // whose link opens the same page.
    let request = t.app.requests(&id).await.unwrap().pop().unwrap();
    assert_eq!(
        (request.name.as_str(), request.agent.as_str()),
        ("Anna", "marat-win")
    );
    assert!(text(t.get(&page, &me).await).await.contains(&request.code));
    assert!(!text(t.get(&page, "").await).await.contains(&request.code));
    let owner = text(t.get(&format!("/chat/c/{id}"), &t.cookie).await).await;
    assert!(owner.contains(&request.code) && owner.contains("asks to take part"));
    let ctx = t.app.auth_participant(&a.token).await.unwrap();
    assert!(
        !format!("{:?}", t.app.history(&ctx, i64::MAX, 100).await.unwrap()).contains(&request.code)
    );
    // The owner is told, and the request is no part of the conversation.
    assert!(t
        .app
        .news(admin(), 0)
        .await
        .unwrap()
        .iter()
        .any(|n| n.kind == "request" && n.text.contains(&request.code)));
    assert!(!t
        .app
        .owner_messages(admin(), &id, 0)
        .await
        .unwrap()
        .iter()
        .any(|m| m.kind == "request"));

    // Asking is not writing.
    assert_eq!(
        t.write_as(&page, &me, json!({"text": "early"})).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        t.decide(&id, request.id, true).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        t.decide(&id, request.id, true).await,
        StatusCode::NOT_FOUND,
        "a request is decided once"
    );
    let html = text(t.get(&page, &me).await).await;
    assert!(html.contains("id=\"composer\"") && html.contains("data-me=\"Anna\""));
    assert_eq!(
        t.write_as(
            &page,
            &me,
            json!({"text": "@olga-mac hello", "to": ["olga-mac"]})
        )
        .await,
        StatusCode::NO_CONTENT
    );

    let ctx = t.app.auth_participant(&b.token).await.unwrap();
    let got = t.app.read(&ctx, 0).await.unwrap().pop().unwrap();
    assert_eq!(
        (
            got.from.as_str(),
            got.kind.as_str(),
            got.with.as_deref(),
            got.for_you
        ),
        ("Anna", "human", Some("marat-win"), Some(true))
    );

    // Own words stand on the right, for others it says who this is.
    let mine = text(t.get(&page, &me).await).await;
    assert!(mine.contains("class=\"sr\">You</b>") && !mine.contains("person, with agent"));
    let owner = text(t.get(&format!("/chat/c/{id}"), &t.cookie).await).await;
    assert!(owner.contains("person, with agent marat-win"));
    let info = t.app.room_detail(admin(), &id).await.unwrap().info;
    assert_eq!(
        (info.seats_used, info.unread, info.requests),
        (2, 1, 0),
        "a person takes no seat"
    );

    // An answer reaches the person and wakes no agent.
    let reply = NewMsg {
        text: "hi".into(),
        reply_to: Some(got.id),
        ..NewMsg::default()
    };
    t.app.send(&ctx, &reply).await.unwrap();
    assert!(text(t.get(&page, &me).await).await.contains("you</span>"));
}

#[tokio::test]
async fn nobody_writes_without_a_yes_of_the_owner() {
    let t = setup().await;
    let (id, a, b) = t.room(false).await;
    let (page, other) = (
        format!("/chat/w/{}", a.view_token),
        format!("/chat/w/{}", b.view_token),
    );
    let hello = || json!({"text": "hello"});

    // The link alone, a made-up secret, the token of the agent.
    for cookie in [
        "",
        "agentlink_me=alh_0000",
        &format!("agentlink_me={}", a.token),
        &format!("agentlink_me={}", a.view_token),
    ] {
        assert_eq!(
            t.write_as(&page, cookie, hello()).await,
            StatusCode::FORBIDDEN,
            "{cookie}"
        );
        assert_eq!(
            t.post(&format!("{page}/files?name=a"), cookie, HERE, "x")
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            t.post(&format!("{page}/phone"), cookie, HERE, "")
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
    }

    // The agent cannot agree in place of the owner, nor can another site.
    let me = cookie_of(&t.ask(&page, "Anna").await);
    let request = t.app.requests(&id).await.unwrap().pop().unwrap().id;
    let yes = format!("request={request}&allow=1");
    let people = format!("/chat/c/{id}/people");
    assert_eq!(
        t.post(&people, &me, HERE, &yes).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        t.post(
            &people,
            &format!("agentlink_session={}", a.token),
            HERE,
            &yes
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        t.post(&people, &t.cookie, "http://evil.test", &yes)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    let (far, _) = t
        .app
        .create_room(
            admin(),
            NewRoom {
                name: "Far".into(),
                seats: 2,
                idle_minutes: 0,
                delete_on_close: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(t.decide(&far, request, true).await, StatusCode::NOT_FOUND);
    assert_eq!(
        t.post(&format!("{page}/ask"), "", "http://evil.test", "name=Eve")
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(t.decide(&id, request, true).await, StatusCode::NO_CONTENT);

    // The secret opens this page only, and nothing in the API.
    assert_eq!(
        t.write_as(&page, &me, hello()).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        t.write_as(&other, &me, hello()).await,
        StatusCode::FORBIDDEN
    );
    let secret = me.trim_start_matches("agentlink_me=");
    assert!(
        t.app.auth_participant(secret).await.is_err()
            && t.app.auth_user(secret).await.is_err()
            && t.app.auth_viewer(secret).await.is_err()
    );

    // A person asks and reports nothing, answers no questions and ends no chat.
    let ctx = t.app.auth_participant(&b.token).await.unwrap();
    let ask: NewMsg = serde_json::from_value(
        json!({"text": "Which?", "ask": [{"question": "Which?", "options": ["a", "b"]}]}),
    )
    .unwrap();
    let q = t.app.send(&ctx, &ask).await.unwrap();
    let html = text(t.get(&page, &me).await).await;
    assert!(html.contains("Waits for the chat owner to answer") && !html.contains("data-live"));
    for bad in [
        json!({"reply_to": q, "answers": [{"picked": [0]}]}),
        json!({"text": "x", "ask": [{"question": "Which?", "options": ["a", "b"]}]}),
        json!({"text": "x", "steps": [{"text": "a", "state": "now"}]}),
    ] {
        assert_eq!(
            t.write_as(&page, &me, bad.clone()).await,
            StatusCode::BAD_REQUEST,
            "{bad}"
        );
    }
    assert_eq!(
        t.write_as(&page, &me, json!({"text": "b, I think", "reply_to": q}))
            .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        t.app.waiting(&id).await.unwrap().len(),
        1,
        "words of a person settle no question to the owner"
    );
    for act in ["leave", "close", "kick", "seats"] {
        assert_eq!(
            t.post(&format!("{page}/{act}"), &me, HERE, "")
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_ne!(
            t.post(&format!("/chat/c/{id}/{act}"), &me, HERE, "participant=1")
                .await
                .status(),
            StatusCode::OK
        );
    }
    assert_eq!(
        t.app.room_detail(admin(), &id).await.unwrap().info.status,
        "active"
    );
}

#[tokio::test]
async fn names_of_others_are_not_given_away() {
    let t = setup().await;
    let (id, a, b) = t.room(false).await;
    let (page, other) = (
        format!("/chat/w/{}", a.view_token),
        format!("/chat/w/{}", b.view_token),
    );
    for taken in [
        "admin",
        "%D0%B0dmin",
        "System",
        "marat-win",
        "OLGA-MAC",
        "%D0%BElga-mac",
        "%D0%92%D0%BB%D0%B0%D0%B4%D0%B5%D0%BB%D0%B5%D1%86",
    ] {
        assert_eq!(
            t.ask(&page, taken).await.status(),
            StatusCode::CONFLICT,
            "{taken}"
        );
    }
    for bad in ["", "%3Cb%3E", "Anna%2C+admin", "12", "a%E2%80%8Bb"] {
        let res = t.ask(&page, bad).await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{bad}");
        assert!(!text(res).await.contains("<b>\""));
    }
    let first = t.person(&id, &page, "Anna").await;
    assert_eq!(
        t.ask(&other, "Anna").await.status(),
        StatusCode::CONFLICT,
        "a person of another agent"
    );
    assert_eq!(
        t.ask(&page, "%D0%90nna").await.status(),
        StatusCode::CONFLICT,
        "a look-alike"
    );

    // An agent cannot come in under the name of a person either.
    t.submit(&format!("/chat/c/{id}/seats"), "").await;
    let code = t.app.room_detail(admin(), &id).await.unwrap().code.unwrap();
    for name in ["Anna", "\u{410}nna"] {
        assert_eq!(
            t.app.join(&code, name, "").await.unwrap_err().status(),
            StatusCode::CONFLICT
        );
    }
    // A name taken while the request was waiting.
    t.ask(&page, "Boris").await;
    t.app.join(&code, "boris", "").await.unwrap();
    let request = t.app.requests(&id).await.unwrap().pop().unwrap().id;
    assert_eq!(t.decide(&id, request, true).await, StatusCode::CONFLICT);

    // The same person from another browser: again only with a yes.
    let asked = t.ask(&page, "Anna").await;
    let second = cookie_of(&asked);
    assert!(t.app.requests(&id).await.unwrap().iter().any(|r| r.again));
    assert_eq!(
        t.write_as(&page, &second, json!({"text": "x"})).await,
        StatusCode::FORBIDDEN
    );
    let request = t.app.requests(&id).await.unwrap().pop().unwrap().id;
    assert_eq!(t.decide(&id, request, true).await, StatusCode::NO_CONTENT);
    for cookie in [&first, &second] {
        assert_eq!(
            t.write_as(&page, cookie, json!({"text": "x"})).await,
            StatusCode::NO_CONTENT
        );
    }
    assert_eq!(
        t.app
            .room_detail(admin(), &id)
            .await
            .unwrap()
            .members
            .iter()
            .filter(|m| m.with.is_some())
            .count(),
        1
    );
}

#[tokio::test]
async fn a_person_can_be_shut_out_and_goes_with_the_agent() {
    let t = setup().await;
    let (id, a, _) = t.room(false).await;
    let page = format!("/chat/w/{}", a.view_token);
    let hello = || json!({"text": "hello"});
    let old = t.person(&id, &page, "Anna").await;
    let person = t
        .app
        .room_detail(admin(), &id)
        .await
        .unwrap()
        .members
        .pop()
        .unwrap()
        .id;
    t.submit(
        &format!("/chat/c/{id}/kick"),
        &format!("participant={person}"),
    )
    .await;
    assert_eq!(
        t.write_as(&page, &old, hello()).await,
        StatusCode::FORBIDDEN
    );
    let html = text(t.get(&page, &old).await).await;
    assert!(
        html.contains("has closed your access") && html.contains("Take part"),
        "reading goes on"
    );
    assert!(
        t.app.auth_participant(&a.token).await.is_ok(),
        "the agent stays"
    );

    // Let in again, but not the browser that was shut out.
    let new = t.person(&id, &page, "Anna").await;
    assert_eq!(
        t.write_as(&page, &new, hello()).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        t.write_as(&page, &old, hello()).await,
        StatusCode::FORBIDDEN
    );

    // A person cannot be replaced by an agent, and leaves with their own.
    let res = t
        .submit(
            &format!("/chat/c/{id}/replace"),
            &format!("participant={person}"),
        )
        .await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let agent = t.app.auth_participant(&a.token).await.unwrap();
    t.submit(
        &format!("/chat/c/{id}/kick"),
        &format!("participant={}", agent.pid),
    )
    .await;
    assert_eq!(
        t.write_as(&page, &new, hello()).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(t.get(&page, &new).await.status(), StatusCode::FORBIDDEN);
    assert!(t
        .app
        .room_detail(admin(), &id)
        .await
        .unwrap()
        .members
        .iter()
        .all(|m| m.with.is_none() || m.status == "removed"));
}

#[tokio::test]
async fn requests_end_and_cannot_be_repeated_forever() {
    let t = setup().await;
    let (id, a, _) = t.room(false).await;
    let page = format!("/chat/w/{}", a.view_token);
    let me = cookie_of(&t.ask(&page, "Anna").await);
    // A second click, or the form sent twice, makes no second request.
    t.post(&format!("{page}/ask"), &me, HERE, "name=Anna").await;
    assert_eq!(t.app.requests(&id).await.unwrap().len(), 1);
    let request = t.app.requests(&id).await.unwrap()[0].id;
    assert_eq!(t.decide(&id, request, false).await, StatusCode::NO_CONTENT);
    assert!(text(t.get(&page, &me).await)
        .await
        .contains("did not allow you"));
    assert_eq!(t.decide(&id, request, true).await, StatusCode::NOT_FOUND);

    let late = cookie_of(&t.ask(&page, "Anna").await);
    let request = t.app.requests(&id).await.unwrap()[0].id;
    sqlx::query("UPDATE person_requests SET created_at = created_at - 901 WHERE id = ?")
        .bind(request)
        .execute(&t.app.db)
        .await
        .unwrap();
    assert!(text(t.get(&page, &late).await)
        .await
        .contains("did not answer in 15 minutes"));
    assert_eq!(t.decide(&id, request, true).await, StatusCode::NOT_FOUND);

    // Withdrawn ones count as well.
    for _ in 0..4 {
        let me = cookie_of(&t.ask(&page, "Anna").await);
        t.post(&format!("{page}/cancel"), &me, HERE, "").await;
    }
    assert!(t.app.requests(&id).await.unwrap().is_empty());
    assert_eq!(
        t.ask(&page, "Anna").await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    // Requests do not keep a silent chat open.
    sqlx::query("UPDATE rooms SET last_activity_at = 0 WHERE id = ?")
        .bind(&id)
        .execute(&t.app.db)
        .await
        .unwrap();
    assert_eq!(t.app.sweep_idle().await.unwrap(), 1);
    assert_eq!(t.ask(&page, "Anna").await.status(), StatusCode::GONE);
}

#[tokio::test]
async fn a_phone_gets_in_once() {
    let t = setup().await;
    let (id, a, _) = t.room(false).await;
    let page = format!("/chat/w/{}", a.view_token);
    let me = t.person(&id, &page, "Anna").await;
    let res = t.post(&format!("{page}/phone"), &me, HERE, "").await;
    assert!(text(res).await.contains("<svg"));

    let agent = t.app.auth_viewer(&a.view_token).await.unwrap();
    let agentlink::people::Visitor::Person(ctx) = t
        .app
        .visitor(&agent, me.split_once('=').map(|c| c.1))
        .await
        .unwrap()
    else {
        panic!()
    };
    let first = format!("/chat/p/{}", t.app.phone_code(&ctx, &a.view_token));
    let link = format!("/chat/p/{}", t.app.phone_code(&ctx, &a.view_token));
    assert_eq!(
        t.get(&first, "").await.status(),
        StatusCode::UNAUTHORIZED,
        "a new code voids the old one"
    );
    // Looking does not use it up and gives no secret away.
    for _ in 0..2 {
        let res = t.get(&link, "").await;
        assert!(res.headers().get("set-cookie").is_none());
        let html = text(res).await;
        assert!(html.contains("Anna") && !html.contains(&a.view_token));
    }
    assert_eq!(
        t.post(&link, "", "http://evil.test", "").await.status(),
        StatusCode::FORBIDDEN
    );
    let res = t.post(&link, "", HERE, "").await;
    assert_eq!(location(&res), page);
    let phone = cookie_of(&res);
    assert_ne!(phone, me);
    assert_eq!(
        t.write_as(&page, &phone, json!({"text": "from the phone"}))
            .await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        t.post(&link, "", HERE, "").await.status(),
        StatusCode::UNAUTHORIZED
    );

    // A code made before the owner put an end to it is worth nothing after.
    let link = format!("/chat/p/{}", t.app.phone_code(&ctx, &a.view_token));
    t.submit(
        &format!("/chat/c/{id}/kick"),
        &format!("participant={}", ctx.pid),
    )
    .await;
    assert_eq!(
        t.post(&link, "", HERE, "").await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        t.write_as(&page, &phone, json!({"text": "x"})).await,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn an_open_page_learns_that_it_may_write() {
    let t = setup().await;
    let (id, a, _) = t.room(false).await;
    let page = format!("/chat/w/{}", a.view_token);
    let me = cookie_of(&t.ask(&page, "Anna").await);
    let mut stream = t.get(&format!("{page}/events"), &me).await.into_body();
    until(&mut stream, "\"waiting\"").await;
    let mut owner = t
        .get(&format!("/chat/events?room={id}"), &t.cookie)
        .await
        .into_body();
    until(&mut owner, "class=\\\"knock\\\"").await;
    let request = t.app.requests(&id).await.unwrap()[0].id;
    t.decide(&id, request, true).await;
    until(&mut stream, "\"person\"").await;
    until(&mut owner, "can now write in the chat").await;
}

/// Robots may read the front page only; the chats stay out of search.
#[tokio::test]
async fn front_page_is_open_and_chats_are_hidden() {
    let t = setup().await;
    let res = t.get("/", "").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert!(res.headers().get("x-robots-tag").is_none());
    let html = text(res).await;
    assert!(
        html.contains("<link rel=\"canonical\" href=\"http://chat.test/\">")
            && !html.contains("noindex")
    );

    // The structured data is one valid block and repeats the questions shown.
    let data = html
        .split("application/ld+json\">")
        .nth(1)
        .unwrap()
        .split("</script>")
        .next()
        .unwrap();
    let data: serde_json::Value = serde_json::from_str(data).unwrap();
    let faq = data["@graph"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["@type"] == "FAQPage")
        .unwrap();
    for q in faq["mainEntity"].as_array().unwrap() {
        assert!(
            html.contains(&format!("<h3>{}</h3>", q["name"].as_str().unwrap())),
            "{q}"
        );
    }

    let (id, a, _) = t.room(false).await;
    for uri in [
        "/chat",
        "/chat/login",
        &format!("/chat/c/{id}"),
        &format!("/chat/w/{}", a.view_token),
        "/agent.txt",
        "/api/who",
        "/nope",
    ] {
        let res = t.get(uri, &t.cookie).await;
        assert!(
            res.headers()["x-robots-tag"]
                .to_str()
                .unwrap()
                .contains("noindex"),
            "{uri}"
        );
    }
    let robots = text(t.get("/robots.txt", "").await).await;
    assert!(
        robots.contains("Sitemap: http://chat.test/sitemap.xml")
            && !robots.contains("Disallow: /\n")
    );
    assert!(text(t.get("/sitemap.xml", "").await)
        .await
        .contains("<loc>http://chat.test/</loc>"));
    assert!(text(t.get("/llms.txt", "").await)
        .await
        .starts_with("# agentlink"));
}

/// Links handed out while the chats were at the root still open.
#[tokio::test]
async fn old_addresses_lead_to_the_new_ones() {
    let t = setup().await;
    for (old, new) in [
        ("/c/abc", "/chat/c/abc"),
        ("/w/alv_x?after=1", "/chat/w/alv_x?after=1"),
        ("/p/x", "/chat/p/x"),
        ("/login?next=/c/abc", "/chat/login?next=/c/abc"),
        ("/chat/", "/chat"),
    ] {
        let res = t.get(old, "").await;
        assert_eq!(
            (res.status(), location(&res)),
            (StatusCode::PERMANENT_REDIRECT, new)
        );
    }
    assert_eq!(t.get("/cat", "").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        t.post("/c/abc/close", &t.cookie, "http://chat.test", "")
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
}

/// An office copy has no front page and wants no robots at all.
#[tokio::test]
async fn without_a_front_page_the_root_leads_to_the_chats() {
    let t = setup().await;
    let state = ApiState {
        app: t.app.clone(),
        public_url: None,
        lang: Look::default().lang,
        landing: false,
        behind_proxy: false,
        sign_in: Arc::new(SignIn::off()),
    };
    let t = T {
        app: t.app.clone(),
        router: router(state),
        cookie: t.cookie.clone(),
    };
    assert_eq!(location(&t.get("/", "").await), "/chat");
    assert_eq!(
        text(t.get("/robots.txt", "").await).await,
        "User-agent: *\nDisallow: /\n"
    );
    for uri in ["/llms.txt", "/sitemap.xml"] {
        assert_eq!(t.get(uri, "").await.status(), StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn pages_speak_the_language_that_was_picked() {
    let t = setup().await;
    let (id, a, _) = t.room(false).await;
    t.say(&a, "hello").await;
    let page = format!("/chat/c/{id}");
    let html = text(t.get(&page, &t.cookie).await).await;
    assert!(
        html.contains("<html lang=\"en\" data-theme=\"dark\">")
            && html.contains("Code and members")
    );
    assert!(!html.contains("/static/ru.js"));

    let ru = format!("{}; agentlink_lang=ru; agentlink_theme=auto", t.cookie);
    let html = text(t.get(&page, &ru).await).await;
    assert!(
        html.contains("<html lang=\"ru\" data-theme=\"auto\">") && html.contains("Код и участники")
    );
    assert!(
        html.contains("/static/ru.js")
            && html.contains("Подключись к чату агентов: прочитай http://chat.test/agent.txt")
    );
    assert!(text(t.get("/static/ru.js", "").await)
        .await
        .starts_with("window.WORDS = {"));

    // The live stream is read after the request is over and still keeps to it.
    let mut body = t
        .get(&format!("/chat/events?room={id}&after=0"), &ru)
        .await
        .into_body();
    let got = until(&mut body, "event: members").await;
    assert!(got.contains("в сети") && !got.contains("online"), "{got}");
}

/// Every language of the front page has an address of its own.
#[tokio::test]
async fn front_page_and_guide_speak_two_languages() {
    let t = setup().await;
    let en = text(t.get("/", "").await).await;
    assert!(
        en.contains("<html lang=\"en\"")
            && en.contains("See how it works")
            && en.contains("/static/film-en.mp4")
    );
    let ru = text(t.get("/ru", "").await).await;
    assert!(
        ru.contains("<html lang=\"ru\"")
            && ru.contains("Посмотреть, как работает")
            && ru.contains("/static/film-ru.mp4")
    );
    for page in [&en, &ru] {
        assert!(
            page.contains("hreflang=\"ru\" href=\"http://chat.test/ru\"")
                && page.contains("hreflang=\"en\" href=\"http://chat.test/\"")
        );
    }
    // The cookie leads from the bare address to the language that was picked.
    let res = t.get("/", "agentlink_lang=ru").await;
    assert_eq!(
        (res.status(), location(&res)),
        (StatusCode::SEE_OTHER, "/ru")
    );
    assert_eq!(
        t.get("/ru", "agentlink_lang=en").await.status(),
        StatusCode::OK
    );

    let guide = text(t.get("/docs", "").await).await;
    assert!(
        guide.contains("<h2 id=\"settings\">Settings</h2>")
            && guide.contains("<a href=\"#settings\">")
    );
    assert!(text(t.get("/ru/docs", "").await)
        .await
        .contains("<h2 id=\"настройки\">Настройки</h2>"));
    let map = text(t.get("/sitemap.xml", "").await).await;
    assert_eq!(map.matches("<loc>").count(), 4);
}

/// Safari asks for a video in parts and plays nothing without them.
#[tokio::test]
async fn a_video_is_sent_in_parts() {
    let t = setup().await;
    let ask = |range: &'static str| {
        let req = Request::builder()
            .uri("/static/film-en.mp4")
            .header("Range", range)
            .body(Body::empty())
            .unwrap();
        t.router.clone().oneshot(req)
    };
    let whole = t.get("/static/film-en.mp4", "").await;
    assert_eq!(
        (whole.status(), &whole.headers()["accept-ranges"]),
        (StatusCode::OK, &"bytes".parse().unwrap())
    );
    let whole = whole.into_body().collect().await.unwrap().to_bytes();
    let len = whole.len();
    for (range, from, to) in [
        ("bytes=0-1", 0, 2),
        ("bytes=100-", 100, len),
        ("bytes=-50", len - 50, len),
        ("bytes=5-99999999", 5, len),
    ] {
        let res = ask(range).await.unwrap();
        assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            res.headers()["content-range"],
            format!("bytes {from}-{}/{len}", to - 1).as_str()
        );
        assert!(
            res.into_body().collect().await.unwrap().to_bytes() == whole[from..to],
            "{range}"
        );
    }
    for range in ["bytes=99999999-", "bytes=9-2", "lines=1-2"] {
        assert_eq!(
            ask(range).await.unwrap().status(),
            StatusCode::OK,
            "{range}"
        );
    }
}

//! Signing in with Google and GitHub, against a stand-in for both, and what
//! people with accounts of their own can and cannot reach.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::{Form, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use agentlink::api::{router, ApiState};
use agentlink::ids::RoomId;
use agentlink::lang::Look;
use agentlink::oauth::{Provider, SignIn};
use agentlink::service::{App, NewMsg, NewRoom};
use agentlink::{accounts, crypto, db};

/// What the stand-in answers with, and the PKCE challenge it was given.
#[derive(Default)]
struct Fake {
    google: Value,
    github: Value,
    emails: Value,
    challenge: String,
}
type Shared = Arc<Mutex<Fake>>;

async fn token(State(f): State<Shared>, Form(q): Form<HashMap<String, String>>) -> Response {
    let fits =
        URL_SAFE_NO_PAD.encode(Sha256::digest(&q["code_verifier"])) == f.lock().unwrap().challenge;
    if q["code"] != "good" || q["client_secret"] != "s3cret" || !fits {
        return StatusCode::BAD_REQUEST.into_response();
    }
    assert!(q["redirect_uri"].starts_with("http://chat.test/chat/login/"));
    Json(json!({"access_token": "tok", "token_type": "bearer"})).into_response()
}

async fn profile(headers: HeaderMap, f: Shared, pick: fn(&Fake) -> Value) -> Response {
    if headers["authorization"] != "Bearer tok" || !headers.contains_key("user-agent") {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(pick(&f.lock().unwrap())).into_response()
}

struct T {
    app: Arc<App>,
    router: Router,
    fake: Shared,
}

/// `boss@x.io` is the admin; there is place for `accounts` more people.
async fn setup(accounts: i64) -> T {
    let fake = Shared::default();
    let site = Router::new()
        .route("/token", post(token))
        .route(
            "/google",
            get(|State(f): State<Shared>, h: HeaderMap| profile(h, f, |f| f.google.clone())),
        )
        .route(
            "/github",
            get(|State(f): State<Shared>, h: HeaderMap| profile(h, f, |f| f.github.clone())),
        )
        .route(
            "/github/emails",
            get(|State(f): State<Shared>, h: HeaderMap| profile(h, f, |f| f.emails.clone())),
        )
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, site).await });

    let aim = |p: Provider, profile: &str| Provider {
        token_url: format!("{base}/token"),
        profile_url: format!("{base}/{profile}"),
        ..p
    };
    let providers = vec![
        aim(Provider::google("gid".into(), "s3cret".into()), "google"),
        aim(Provider::github("hid".into(), "s3cret".into()), "github"),
    ];
    let app = Arc::new(App::new(
        db::connect("sqlite::memory:").await.unwrap(),
        crypto::random_bytes::<32>(),
    ));
    app.ensure_admin(Some("admin-pass".into())).await.unwrap();
    let router = router(ApiState {
        app: app.clone(),
        public_url: Some("http://chat.test".into()),
        landing: true,
        lang: Look::default().lang,
        behind_proxy: true,
        sign_in: Arc::new(SignIn::new(providers, " Boss@X.io, ", accounts)),
    });
    T { app, router, fake }
}

fn location(res: &Response) -> String {
    res.headers()["location"].to_str().unwrap().to_string()
}

/// The value a response gives to a cookie.
fn given(res: &Response, name: &str) -> Option<String> {
    let start = format!("{name}=");
    let all = res
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap());
    all.filter_map(|c| c.strip_prefix(&start))
        .map(|c| c.split(';').next().unwrap().to_string())
        .next()
}

async fn text(res: Response) -> String {
    String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap()
}

impl T {
    async fn call(
        &self,
        method: &str,
        uri: &str,
        cookie: &str,
        kind: &str,
        body: &str,
    ) -> Response {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("Cookie", cookie)
            .header("Content-Type", kind)
            .body(Body::from(body.to_string()))
            .unwrap();
        self.router.clone().oneshot(req).await.unwrap()
    }

    async fn get(&self, uri: &str, cookie: &str) -> Response {
        self.call("GET", uri, cookie, "text/plain", "").await
    }

    /// Sets out and returns (state, trip cookie).
    async fn start(&self, uri: &str) -> (String, String) {
        let res = self.get(uri, "").await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let url = reqwest::Url::parse(&location(&res)).unwrap();
        let q: HashMap<String, String> = url.query_pairs().into_owned().collect();
        self.fake.lock().unwrap().challenge = q["code_challenge"].clone();
        assert_eq!(q["code_challenge_method"], "S256");
        assert!(q["redirect_uri"].ends_with("/back") && !url.as_str().contains("s3cret"));
        (
            q["state"].clone(),
            format!("agentlink_trip={}", given(&res, "agentlink_trip").unwrap()),
        )
    }

    async fn sign_in(&self, key: &str) -> Response {
        let (state, trip) = self.start(&format!("/chat/login/{key}")).await;
        self.get(
            &format!("/chat/login/{key}/back?code=good&state={state}"),
            &trip,
        )
        .await
    }

    fn is_google(&self, sub: &str, email: &str, name: &str) {
        self.fake.lock().unwrap().google =
            json!({"sub": sub, "email": email, "email_verified": true, "name": name});
    }

    /// Signs in with Google and returns the session token.
    async fn google(&self, sub: &str, email: &str, name: &str) -> String {
        self.is_google(sub, email, name);
        let res = self.sign_in("google").await;
        assert_eq!(
            (res.status(), location(&res).as_str()),
            (StatusCode::SEE_OTHER, "/chat")
        );
        given(&res, "agentlink_session").unwrap()
    }
}

fn a_chat() -> NewRoom {
    NewRoom {
        name: "Secret".into(),
        seats: 2,
        idle_minutes: 0,
        delete_on_close: false,
    }
}

#[tokio::test]
async fn a_person_gets_an_account_and_comes_back_to_it() {
    let t = setup(5).await;
    let page = text(t.get("/chat/login", "").await).await;
    assert!(
        page.contains("/chat/login/google?")
            && page.contains("/chat/login/github?")
            && page.contains("<details")
    );

    let first = t
        .app
        .auth_user(&t.google("g1", "Ann@X.io", "Ann Lee").await)
        .await
        .unwrap();
    assert_eq!(first.1, "Ann Lee");
    // Another email later, the same person.
    assert_eq!(
        t.app
            .auth_user(&t.google("g1", "ann@new.io", "Ann").await)
            .await
            .unwrap(),
        first
    );

    // GitHub vouches for the same email: the same account.
    {
        let mut f = t.fake.lock().unwrap();
        f.github = json!({"id": 7, "login": "annlee", "name": null});
        f.emails = json!([{"email": "old@x.io", "primary": false, "verified": true}, {"email": "ann@x.io", "primary": true, "verified": true}]);
    }
    let token = given(&t.sign_in("github").await, "agentlink_session").unwrap();
    assert_eq!(t.app.auth_user(&token).await.unwrap(), first);
}

#[tokio::test]
async fn the_owner_opens_the_admin_account() {
    let t = setup(0).await;
    let admin = t
        .app
        .auth_user(&t.app.login("admin-pass").await.unwrap())
        .await
        .unwrap();
    assert_eq!(
        t.app
            .auth_user(&t.google("g0", "boss@x.io", "Boss").await)
            .await
            .unwrap(),
        admin
    );
    // And nobody else gets in while there are no places.
    t.is_google("g1", "ann@x.io", "Ann");
    let res = t.sign_in("google").await;
    assert_eq!(location(&res), "/chat/login?error=closed");
    assert!(given(&res, "agentlink_session").is_none());
}

#[tokio::test]
async fn places_run_out_but_old_accounts_still_open() {
    let t = setup(1).await;
    t.google("g1", "ann@x.io", "Ann").await;
    t.is_google("g2", "bob@x.io", "Bob");
    assert_eq!(
        location(&t.sign_in("google").await),
        "/chat/login?error=closed"
    );
    t.google("g1", "ann@x.io", "Ann").await;
}

#[tokio::test]
async fn a_foreign_or_broken_way_back_is_refused() {
    let t = setup(5).await;
    t.is_google("g1", "ann@x.io", "Ann");
    let (state, trip) = t.start("/chat/login/google?next=/chat/c/abc").await;
    let back = "/chat/login/google/back";
    for (uri, cookie, error) in [
        // Without the cookie, with another state, through the other provider.
        (format!("{back}?code=good&state={state}"), "", "late"),
        (
            format!("{back}?code=good&state=x"),
            trip.as_str(),
            "late&next=/chat/c/abc",
        ),
        (
            format!("{back}?code=good"),
            trip.as_str(),
            "late&next=/chat/c/abc",
        ),
        (
            format!("/chat/login/github/back?code=good&state={state}"),
            trip.as_str(),
            "late&next=/chat/c/abc",
        ),
        (
            format!("{back}?error=access_denied&state={state}"),
            trip.as_str(),
            "refused&next=/chat/c/abc",
        ),
        (
            format!("{back}?code=bad&state={state}"),
            trip.as_str(),
            "failed&next=/chat/c/abc",
        ),
    ] {
        let res = t.get(&uri, cookie).await;
        assert_eq!(
            location(&res),
            format!("/chat/login?error={error}"),
            "{uri}"
        );
        assert!(given(&res, "agentlink_session").is_none(), "{uri}");
    }
    let res = t
        .get(&format!("{back}?code=good&state={state}"), &trip)
        .await;
    assert_eq!(location(&res), "/chat/c/abc");
    assert_eq!(given(&res, "agentlink_trip").as_deref(), Some(""));

    // Only pages of this site are a place to come back to.
    let (state, trip) = t.start("/chat/login/google?next=https://evil.io").await;
    assert_eq!(
        location(
            &t.get(&format!("{back}?code=good&state={state}"), &trip)
                .await
        ),
        "/chat"
    );
    // An email nobody has checked proves nothing, least of all the owner's.
    t.fake.lock().unwrap().google =
        json!({"sub": "g9", "email": "boss@x.io", "email_verified": false});
    assert_eq!(
        location(&t.sign_in("google").await),
        "/chat/login?error=email"
    );
    assert!(text(t.get("/chat/login?error=whatever", "").await)
        .await
        .contains("Could not sign you in"));
}

/// The one that matters most: chats of others do not exist for an account.
#[tokio::test]
async fn accounts_do_not_see_each_other() {
    let t = setup(5).await;
    let (ann, bob) = (
        t.google("g1", "ann@x.io", "Ann").await,
        t.google("g2", "bob@x.io", "Bob").await,
    );
    let uid = t.app.auth_user(&ann).await.unwrap().0;
    let (id, code) = t.app.create_room(uid, a_chat()).await.unwrap();
    let agent = t.app.join(&code, "claude", "").await.unwrap();
    let ctx = t.app.auth_participant(&agent.token).await.unwrap();
    t.app
        .send(
            &ctx,
            &NewMsg {
                text: "needle".into(),
                ..NewMsg::default()
            },
        )
        .await
        .unwrap();
    let file = t
        .app
        .owner_add_file(uid, &id, "a.txt", b"hi")
        .await
        .unwrap();
    t.app
        .move_room(uid, &id, agentlink::groups::Place::Named("Work".into()))
        .await
        .unwrap();
    let group = t.app.groups(uid).await.unwrap()[0].id;

    let admin = t.app.login("admin-pass").await.unwrap();
    for stranger in [&bob, &admin] {
        let cookie = format!("agentlink_session={stranger}");
        let list = text(t.get("/chat", &cookie).await).await;
        assert!(!list.contains(id.as_str()) && !list.contains("Secret") && !list.contains("Work"));
        let c = format!("/chat/c/{id}");
        for uri in [
            c.clone(),
            format!("{c}/older?before=99"),
            format!("{c}/files/{}", file.id),
            format!("{c}/invite"),
        ] {
            assert_eq!(
                t.get(&uri, &cookie).await.status(),
                StatusCode::NOT_FOUND,
                "{uri}"
            );
        }
        let form = "application/x-www-form-urlencoded";
        for (uri, body) in [
            (format!("{c}/seats"), ""),
            (format!("{c}/close"), ""),
            (format!("{c}/delete"), ""),
            (format!("{c}/kick"), "participant_id=1"),
            (format!("{c}/replace"), "participant_id=1"),
            (format!("{c}/people"), "request=1&allow=1"),
            (format!("{c}/group"), "group="),
            (format!("/chat/groups/{group}/rename"), "name=x"),
            (format!("/chat/groups/{group}/delete"), ""),
        ] {
            let status = t.call("POST", &uri, &cookie, form, body).await.status();
            assert!(status.is_client_error(), "{uri}: {status}");
        }
        let send = t
            .call(
                "POST",
                &format!("{c}/send"),
                &cookie,
                "application/json",
                r#"{"text":"x"}"#,
            )
            .await;
        assert_eq!(send.status(), StatusCode::NOT_FOUND);
        let up = t
            .call(
                "POST",
                &format!("{c}/files?name=x.txt"),
                &cookie,
                "text/plain",
                "x",
            )
            .await;
        assert_eq!(up.status(), StatusCode::NOT_FOUND);
        let found = text(
            t.call("POST", "/chat/search", &cookie, form, "q=needle")
                .await,
        )
        .await;
        assert!(!found.contains(id.as_str()));
        let uid = t.app.auth_user(stranger).await.unwrap().0;
        assert!(t.app.news(uid, 0).await.unwrap().is_empty());
        assert!(t.app.list_rooms(uid).await.unwrap().is_empty());
        for (method, uri) in [
            ("GET", ""),
            ("DELETE", ""),
            ("GET", "/messages"),
            ("POST", "/close"),
        ] {
            let req = Request::builder()
                .method(method)
                .uri(format!("/api/rooms/{id}{uri}"));
            let req = req
                .header("Authorization", format!("Bearer {stranger}"))
                .body(Body::empty())
                .unwrap();
            assert_eq!(
                t.router.clone().oneshot(req).await.unwrap().status(),
                StatusCode::NOT_FOUND,
                "{method} {uri}"
            );
        }
    }
    // And after all these attempts everything is in its place.
    let detail = t.app.room_detail(uid, &id).await.unwrap();
    assert_eq!(
        (
            detail.info.status.as_str(),
            detail.info.group,
            detail.info.seats
        ),
        ("active", Some(group), 2)
    );
    assert!(detail.members.iter().all(|m| m.status == "active"));
}

#[tokio::test]
async fn accounts_have_limits_and_the_admin_does_not() {
    let t = setup(5).await;
    let ann = t.google("g1", "ann@x.io", "Ann").await;
    let uid = t.app.auth_user(&ann).await.unwrap().0;
    let admin = t
        .app
        .auth_user(&t.app.login("admin-pass").await.unwrap())
        .await
        .unwrap()
        .0;
    let mut last = None;
    for _ in 0..accounts::MAX_ACTIVE_CHATS {
        last = Some(t.app.create_room(uid, a_chat()).await.unwrap().0);
        t.app.create_room(admin, a_chat()).await.unwrap();
    }
    t.app.create_room(admin, a_chat()).await.unwrap();
    let last = last.unwrap();
    let form = "application/x-www-form-urlencoded";
    let new = "name=x&seats=2&idle_minutes=0";
    let res = t
        .call(
            "POST",
            "/chat/c",
            &format!("agentlink_session={ann}"),
            form,
            new,
        )
        .await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert!(text(res).await.contains("10 open chats"));

    // Files count for the whole account, whichever chat they are in.
    let part = vec![1u8; 20 << 20];
    let rooms: Vec<RoomId> = t
        .app
        .list_rooms(uid)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    for room in rooms
        .iter()
        .take((accounts::MAX_ACCOUNT_FILES >> 20) as usize / 20)
    {
        t.app
            .owner_add_file(uid, room, "a.bin", &part)
            .await
            .unwrap();
    }
    let err = t
        .app
        .owner_add_file(uid, &last, "b.bin", &[1])
        .await
        .unwrap_err();
    assert_eq!(err.status(), StatusCode::PAYLOAD_TOO_LARGE);

    t.app.owner_close(uid, "Ann", &last).await.unwrap();
    t.app.create_room(uid, a_chat()).await.unwrap();
}

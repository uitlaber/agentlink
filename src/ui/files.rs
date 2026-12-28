//! Files: sending, showing and downloading.

use axum::extract::{Path, Query, Request, State};
use axum::http::header::CONTENT_SECURITY_POLICY;
use axum::http::{HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Redirect, Response};
use axum::Json;
use serde::Deserialize;

use crate::api::{file_body, file_response, ApiState, UploadQuery};
use crate::error::AppError;
use crate::ids::RoomId;
use crate::service::FileInfo;

use super::{at, on_watch, owner, Page, St};

pub(super) async fn upload(
    State(st): St,
    headers: HeaderMap,
    Path(id): Path<RoomId>,
    Query(q): Query<UploadQuery>,
    req: Request,
) -> Result<Json<FileInfo>, AppError> {
    let (uid, _) = owner(&st, &headers).await?;
    Ok(Json(
        st.app
            .owner_add_file(uid, &id, &q.name, &file_body(req).await?)
            .await?,
    ))
}

#[derive(Deserialize)]
pub(super) struct FileQuery {
    /// Look at it in the browser instead of downloading.
    open: Option<String>,
    /// The page is shown inside the chat.
    framed: Option<String>,
}

pub(super) async fn file(
    State(st): St,
    headers: HeaderMap,
    Path((id, file)): Path<(RoomId, String)>,
    Query(q): Query<FileQuery>,
) -> Page {
    let run = async {
        let (uid, _) = owner(&st, &headers).await?;
        let found = st.app.owner_file(uid, &id, &file).await?;
        Ok(show_file(&st, &id, found, &q))
    };
    run.await.map_err(at(format!("/chat/c/{id}")))
}

pub(super) async fn watch_file(
    State(st): St,
    Path((token, file)): Path<(String, String)>,
    Query(q): Query<FileQuery>,
) -> Page {
    let run = async {
        let ctx = st.app.auth_viewer(&token).await?;
        let found = st.app.member_file(&ctx, &file).await?;
        Ok(show_file(&st, &ctx.room.id, found, &q))
    };
    run.await.map_err(on_watch)
}

fn show_file(
    st: &ApiState,
    room: &RoomId,
    (file, body): (FileInfo, Vec<u8>),
    q: &FileQuery,
) -> Response {
    let open = q.open.is_some();
    if open && file.mime == "text/html" {
        // A page may run scripts, and those can read their own address. So it
        // gets an address of its own, without the watch token in it.
        let key = st.app.view_key(room, &file.id, 0);
        let framed = if q.framed.is_some() { "?framed=1" } else { "" };
        return Redirect::to(&format!("/chat/view/{room}/{}/{key}{framed}", file.id))
            .into_response();
    }
    let inline = open && (file.mime.starts_with("image/") || file.mime.starts_with("text/"));
    file_response(&file, body, inline)
}

/// An HTML file from the chat, locked in: no cookies of this site, no network.
pub(super) async fn view(
    State(st): St,
    Path((room, file, key)): Path<(RoomId, String, String)>,
    Query(q): Query<FileQuery>,
) -> Page {
    let (file, mut body) = st
        .app
        .file_by_key(&room, &file, &key)
        .await
        .map_err(on_watch)?;
    if q.framed.is_some() {
        // The chat cannot look into the frame, so the page tells its height.
        body.extend_from_slice(
            b"\n<script>(()=>{const e=document.documentElement,f=()=>parent.postMessage({height:e.scrollHeight},'*');\
              new ResizeObserver(f).observe(e);document.body&&new ResizeObserver(f).observe(document.body);f()})()</script>",
        );
    }
    let mut res = file_response(&file, body, true);
    let h = res.headers_mut();
    h.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
             img-src data: blob:; font-src data:; media-src data: blob:; base-uri 'none'; form-action 'none'; \
             frame-ancestors 'self'",
        ),
    );
    Ok(res)
}

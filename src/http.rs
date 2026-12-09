//! HTTP(S) API and the PWA.

use crate::Ctx;
use crate::auth::COOKIE;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use std::convert::Infallible;
use std::sync::Arc;

type St = State<Arc<Ctx>>;

struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}

fn bad(msg: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, msg.into())
}

fn token_from(headers: &HeaderMap) -> Option<String> {
    if let Some(v) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok())
        && let Some(t) = v.strip_prefix("Bearer ")
    {
        return Some(t.trim().to_string());
    }
    let cookies = headers.get(header::COOKIE)?.to_str().ok()?;
    cookies.split(';').find_map(|c| c.trim().strip_prefix(&format!("{COOKIE}=")).map(str::to_string))
}

async fn require_auth(State(ctx): St, req: Request, next: Next) -> Response {
    match token_from(req.headers()).and_then(|t| ctx.auth.check(&t)) {
        Some(_) => next.run(req).await,
        None => ApiError(StatusCode::UNAUTHORIZED, "not paired".into()).into_response(),
    }
}

// ------------------------------------------------------------------ static

macro_rules! asset {
    ($path:literal, $mime:literal) => {
        || async {
            (
                [(header::CONTENT_TYPE, $mime), (header::CACHE_CONTROL, "no-cache")],
                include_str!(concat!("../web/", $path)),
            )
        }
    };
}

macro_rules! png {
    ($path:literal) => {
        || async {
            (
                [(header::CONTENT_TYPE, "image/png"), (header::CACHE_CONTROL, "no-cache")],
                &include_bytes!(concat!("../web/", $path))[..],
            )
        }
    };
}

// ------------------------------------------------------------------ handlers

/// Changes whenever the phone app's files do, so an open app knows to reload.
fn web_build() -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    (include_str!("../web/app.js"), include_str!("../web/style.css"), include_str!("../web/index.html")).hash(&mut h);
    format!("{:x}", h.finish())
}

async fn status(State(ctx): St, headers: HeaderMap) -> impl IntoResponse {
    let paired = token_from(&headers).and_then(|t| ctx.auth.check(&t)).is_some();
    let host = std::fs::read_to_string("/etc/hostname").unwrap_or_default().trim().to_string();
    Json(json!({ "paired": paired, "host": host, "version": env!("CARGO_PKG_VERSION"), "build": web_build() }))
}

#[derive(Deserialize)]
struct PairStart {
    name: Option<String>,
}

async fn pair_start(State(ctx): St, Json(req): Json<PairStart>) -> Result<impl IntoResponse, ApiError> {
    let name = req.name.unwrap_or_default();
    let (id, code) = ctx.auth.start(&name).map_err(|e| ApiError(StatusCode::TOO_MANY_REQUESTS, e.to_string()))?;
    let who = if name.is_empty() { "a phone".to_string() } else { format!("\"{name}\"") };
    tracing::info!("pairing requested by {who}; code shown on desktop");
    let _ = tokio::process::Command::new("notify-send")
        .args(["-a", "Hyprhole", "-u", "critical", "-t", "120000", "Hyprhole pairing"])
        .arg(format!("Code for {who}: {code}"))
        .spawn();
    Ok(Json(json!({ "pair_id": id })))
}

#[derive(Deserialize)]
struct PairFinish {
    pair_id: String,
    code: String,
}

async fn pair_finish(State(ctx): St, Json(req): Json<PairFinish>) -> Result<Response, ApiError> {
    let token = ctx.auth.finish(&req.pair_id, &req.code).map_err(|e| ApiError(StatusCode::FORBIDDEN, e.to_string()))?;
    let secure = if ctx.cfg.tls().is_some() { "; Secure" } else { "" };
    let cookie = format!("{COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age=315360000{secure}");
    let mut resp = Json(json!({ "ok": true })).into_response();
    resp.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_str(&cookie).unwrap());
    tracing::info!("new device paired");
    Ok(resp)
}

async fn windows(State(ctx): St) -> impl IntoResponse {
    Json(ctx.windows.list().await)
}

#[derive(Deserialize)]
struct ThumbQ {
    w: Option<u32>,
}

async fn thumb(State(ctx): St, Path(addr): Path<String>, Query(q): Query<ThumbQ>) -> Result<Response, ApiError> {
    let addr = addr.trim_end_matches(".jpg");
    if !addr.trim_start_matches("0x").chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(bad("bad address"));
    }
    let jpeg = ctx.thumbs.get(addr, q.w).await.map_err(|e| ApiError(StatusCode::NOT_FOUND, format!("{e:#}")))?;
    Ok(([(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "no-store")], jpeg).into_response())
}

async fn apps(State(ctx): St) -> impl IntoResponse {
    Json(ctx.apps.read().await.clone())
}

async fn app_icon(State(ctx): St, Path(id): Path<String>) -> Result<Response, ApiError> {
    let path = ctx
        .apps
        .read()
        .await
        .iter()
        .find(|a| a.id == id)
        .and_then(|a| a.icon.clone())
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "no icon".into()))?;
    let mime = if path.extension().is_some_and(|e| e == "svg") { "image/svg+xml" } else { "image/png" };
    let data = tokio::fs::read(&path).await.map_err(|e| ApiError(StatusCode::NOT_FOUND, e.to_string()))?;
    Ok(([(header::CONTENT_TYPE, mime), (header::CACHE_CONTROL, "max-age=86400")], data).into_response())
}

async fn reload_apps(State(ctx): St) -> impl IntoResponse {
    ctx.reload_apps().await;
    Json(json!({ "ok": true, "count": ctx.apps.read().await.len() }))
}

async fn session(State(ctx): St, Json(req): Json<crate::stream::Offer>) -> Result<impl IntoResponse, ApiError> {
    let answer = ctx.stream.offer(&ctx, req).await?;
    Ok(Json(answer))
}

async fn end_session(State(ctx): St) -> impl IntoResponse {
    ctx.stream.end(&ctx).await;
    Json(json!({ "ok": true }))
}

async fn events(State(ctx): St) -> Sse<impl futures::Stream<Item = Result<SseEvent, Infallible>>> {
    let initial = ctx.windows.list().await;
    let rx = ctx.windows.changed.subscribe();
    let first = futures::stream::once(async move {
        Ok::<_, Infallible>(SseEvent::default().event("windows").json_data(initial).unwrap())
    });
    let rest = futures::stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(list) => {
                    return Some((Ok(SseEvent::default().event("windows").json_data(list).unwrap()), rx));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => return None,
            }
        }
    });
    use futures::StreamExt;
    Sse::new(first.chain(rest)).keep_alive(KeepAlive::default())
}

/// Phone settings plus the desktop's frame style (read-only), shared by every client.
async fn get_settings(State(ctx): St) -> Result<impl IntoResponse, ApiError> {
    let s = ctx.phone.settings().await;
    let frame = ctx.hypr.frame_style().await?;
    Ok(Json(json!({ "borders": s.borders, "fit_keyboard": s.fit_keyboard, "touch": s.touch, "frame": frame })))
}

/// Change some settings; fields left out keep their value.
async fn put_settings(State(ctx): St, Json(patch): Json<serde_json::Value>) -> Result<impl IntoResponse, ApiError> {
    let mut s = serde_json::to_value(ctx.phone.settings().await).map_err(anyhow::Error::from)?;
    let (Some(cur), Some(patch)) = (s.as_object_mut(), patch.as_object()) else {
        return Err(bad("expected an object"));
    };
    for (k, v) in patch {
        if cur.contains_key(k) {
            cur.insert(k.clone(), v.clone());
        }
    }
    let s = serde_json::from_value(s).map_err(|e| bad(format!("bad settings: {e}")))?;
    ctx.phone.set_settings(s).await;
    get_settings(State(ctx)).await
}

async fn not_found() -> impl IntoResponse {
    (StatusCode::NOT_FOUND, Body::from("not found"))
}

const MAX_UPLOAD: usize = 512 << 20;

#[derive(Deserialize)]
struct UploadQuery {
    name: String,
}

/// A file shared from the phone (raw body) lands in ~/Downloads.
async fn upload(Query(q): Query<UploadQuery>, body: axum::body::Bytes) -> Result<impl IntoResponse, ApiError> {
    let path = save_download(&q.name, &body).await?;
    Ok(Json(json!({ "path": path })))
}

/// PWA Web Share Target: files → ~/Downloads, text/URL → pasted into the open window.
async fn share(State(ctx): St, mut form: Multipart) -> Result<impl IntoResponse, ApiError> {
    let (mut title, mut text, mut url) = (String::new(), String::new(), String::new());
    while let Some(field) = form.next_field().await.map_err(|e| bad(e.to_string()))? {
        let name = field.name().unwrap_or_default().to_owned();
        match name.as_str() {
            "files" => {
                let file = field.file_name().unwrap_or("shared-file").to_owned();
                let data = field.bytes().await.map_err(|e| bad(e.to_string()))?;
                if !data.is_empty() {
                    save_download(&file, &data).await?;
                }
            }
            "title" | "text" | "url" => {
                let v = field.text().await.map_err(|e| bad(e.to_string()))?;
                *match name.as_str() {
                    "title" => &mut title,
                    "text" => &mut text,
                    _ => &mut url,
                } = v;
            }
            _ => {}
        }
    }
    if let Some(t) = shared_text(&title, &text, &url) {
        if ctx.phone.active().await.is_some() {
            crate::clip::paste(&ctx, &t).await?;
        } else {
            crate::clip::set(&t).await?;
        }
    }
    Ok(Redirect::to("/"))
}

/// What to paste for a share: the text, plus the URL if the text doesn't already contain it
/// (apps put the link in either field); the title only when there's nothing else.
fn shared_text(title: &str, text: &str, url: &str) -> Option<String> {
    let (text, url) = (text.trim(), url.trim());
    let s = match (text.is_empty(), url.is_empty()) {
        (false, false) if !text.contains(url) => format!("{text} {url}"),
        (false, _) => text.to_owned(),
        (true, false) => url.to_owned(),
        (true, true) => title.trim().to_owned(),
    };
    (!s.is_empty()).then_some(s)
}

/// A safe file name inside ~/Downloads that doesn't overwrite anything.
fn download_path(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let base = name.rsplit(['/', '\\']).next().unwrap_or_default().replace('\0', "");
    let base = base.trim_start_matches('.').trim();
    let base = if base.is_empty() { "shared-file" } else { base };
    let (stem, ext) = match base.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
        _ => (base, String::new()),
    };
    let mut p = dir.join(base);
    let mut n = 1;
    while p.exists() {
        p = dir.join(format!("{stem} ({n}){ext}"));
        n += 1;
    }
    p
}

async fn save_download(name: &str, data: &[u8]) -> Result<String, ApiError> {
    let dir = crate::config::home().join("Downloads");
    tokio::fs::create_dir_all(&dir).await.map_err(anyhow::Error::from)?;
    let path = download_path(&dir, name);
    tokio::fs::write(&path, data).await.map_err(anyhow::Error::from)?;
    let shown = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    tracing::info!("received {} from the phone ({} bytes)", path.display(), data.len());
    let _ = tokio::process::Command::new("notify-send")
        .args(["-a", "Hyprhole", "Received from your phone"])
        .arg(format!("{shown} is in Downloads"))
        .spawn();
    Ok(path.to_string_lossy().into_owned())
}

pub fn router(ctx: Arc<Ctx>) -> Router {
    let api = Router::new()
        .route("/api/windows", get(windows))
        .route("/api/windows/{addr}/thumb", get(thumb))
        .route("/api/apps", get(apps))
        .route("/api/apps/reload", post(reload_apps))
        .route("/api/apps/{id}/icon", get(app_icon))
        .route("/api/session", post(session).delete(end_session))
        .route("/api/events", get(events))
        .route("/api/settings", get(get_settings).put(put_settings))
        .route("/api/upload", post(upload).layer(DefaultBodyLimit::max(MAX_UPLOAD)))
        .route("/share", post(share).layer(DefaultBodyLimit::max(MAX_UPLOAD)))
        .route_layer(middleware::from_fn_with_state(ctx.clone(), require_auth));
    Router::new()
        .route("/", get(asset!("index.html", "text/html; charset=utf-8")))
        .route("/app.js", get(asset!("app.js", "text/javascript; charset=utf-8")))
        .route("/style.css", get(asset!("style.css", "text/css; charset=utf-8")))
        .route("/sw.js", get(asset!("sw.js", "text/javascript; charset=utf-8")))
        .route("/manifest.webmanifest", get(asset!("manifest.webmanifest", "application/manifest+json")))
        .route("/icon.svg", get(asset!("icon.svg", "image/svg+xml")))
        // iOS ignores SVG home-screen icons.
        .route("/icon-180.png", get(png!("icon-180.png")))
        .route("/icon-512.png", get(png!("icon-512.png")))
        .route("/api/status", get(status))
        .route("/api/pair/start", post(pair_start))
        .route("/api/pair/finish", post(pair_finish))
        .merge(api)
        .fallback(not_found)
        .layer(axum::extract::DefaultBodyLimit::max(256 * 1024))
        .with_state(ctx)
}

#[cfg(test)]
mod share_tests {
    use super::{download_path, shared_text};

    #[test]
    fn shared_text_combines_without_duplicating_the_link() {
        assert_eq!(shared_text("T", "look", "https://x.y").as_deref(), Some("look https://x.y"));
        assert_eq!(shared_text("T", "look https://x.y", "https://x.y").as_deref(), Some("look https://x.y"));
        assert_eq!(shared_text("T", "", "https://x.y").as_deref(), Some("https://x.y"));
        assert_eq!(shared_text("Title", " ", "").as_deref(), Some("Title"));
        assert_eq!(shared_text("", "", ""), None);
    }

    #[test]
    fn download_names_are_confined_and_unique() {
        let dir = std::env::temp_dir().join(format!("hyprhole-dl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(download_path(&dir, "../../etc/passwd"), dir.join("passwd"));
        assert_eq!(download_path(&dir, ".bashrc"), dir.join("bashrc"));
        assert_eq!(download_path(&dir, ""), dir.join("shared-file"));
        std::fs::write(dir.join("a.pdf"), b"x").unwrap();
        assert_eq!(download_path(&dir, "a.pdf"), dir.join("a (1).pdf"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

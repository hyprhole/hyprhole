//! HTTP(S) API and the PWA.

use crate::Ctx;
use crate::auth::COOKIE;
use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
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

// ------------------------------------------------------------------ handlers

async fn status(State(ctx): St, headers: HeaderMap) -> impl IntoResponse {
    let paired = token_from(&headers).and_then(|t| ctx.auth.check(&t)).is_some();
    let host = std::fs::read_to_string("/etc/hostname").unwrap_or_default().trim().to_string();
    Json(json!({ "paired": paired, "host": host, "version": env!("CARGO_PKG_VERSION") }))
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
    Ok(Json(json!({ "borders": s.borders, "fit_keyboard": s.fit_keyboard, "frame": frame })))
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
        .route_layer(middleware::from_fn_with_state(ctx.clone(), require_auth));
    Router::new()
        .route("/", get(asset!("index.html", "text/html; charset=utf-8")))
        .route("/app.js", get(asset!("app.js", "text/javascript; charset=utf-8")))
        .route("/style.css", get(asset!("style.css", "text/css; charset=utf-8")))
        .route("/sw.js", get(asset!("sw.js", "text/javascript; charset=utf-8")))
        .route("/manifest.webmanifest", get(asset!("manifest.webmanifest", "application/manifest+json")))
        .route("/icon.svg", get(asset!("icon.svg", "image/svg+xml")))
        .route("/api/status", get(status))
        .route("/api/pair/start", post(pair_start))
        .route("/api/pair/finish", post(pair_finish))
        .merge(api)
        .fallback(not_found)
        .layer(axum::extract::DefaultBodyLimit::max(256 * 1024))
        .with_state(ctx)
}

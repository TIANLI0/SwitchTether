//! Terminal endpoints (step-up scope `terminal`).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{idempotent, require_step_up, ApiContext, AuthDevice};
use crate::error::{ApiError, ApiResult};
use crate::stepup::Scope;
use crate::terminal::{CreateTerminal, Line, Terminal};

pub fn routes() -> Router<Arc<ApiContext>> {
    Router::new()
        .route("/v1/terminals", get(list).post(create))
        .route("/v1/terminals/:id", get(info).delete(kill))
        .route("/v1/terminals/:id/resize", post(resize))
        .route("/v1/terminals/:id/scrollback", get(scrollback))
        .route("/v1/terminals/:id/stream", get(stream))
}

async fn list(State(ctx): State<Arc<ApiContext>>, _d: AuthDevice) -> Json<Value> {
    Json(
        json!({ "terminals": ctx.terminals.list(), "shells": crate::terminal::available_shells() }),
    )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateBody {
    command_id: Option<String>,
    #[serde(flatten)]
    req: CreateTerminal,
}

async fn create(
    State(ctx): State<Arc<ApiContext>>,
    dev: AuthDevice,
    Json(body): Json<CreateBody>,
) -> Response {
    if let Err(e) = require_step_up(&ctx, &dev, Scope::Terminal) {
        return e.into_response();
    }
    let c = ctx.clone();
    let req = body.req;
    idempotent(
        &ctx,
        dev.id().to_string(),
        body.command_id,
        "terminal.create",
        || async move {
            let mgr = c.terminals.clone();
            let owner = dev.id().to_string();
            let t = tokio::task::spawn_blocking(move || mgr.create(req, Some(owner)))
                .await?
                .map_err(|e| ApiError::validation(e.to_string()))?;
            let info = t.info();
            c.registry.audit(
                Some(dev.id()),
                "terminal.create",
                Some(&info.cwd),
                "ok",
                Some(&format!("shell={} id={}", info.shell, info.id)),
            );
            Ok(json!(info))
        },
    )
    .await
}

fn get_term(ctx: &ApiContext, id: &str) -> ApiResult<Arc<Terminal>> {
    ctx.terminals
        .get(id)
        .ok_or_else(|| ApiError::not_found("unknown terminal"))
}

async fn info(
    State(ctx): State<Arc<ApiContext>>,
    _d: AuthDevice,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!(get_term(&ctx, &id)?.info())))
}

async fn kill(
    State(ctx): State<Arc<ApiContext>>,
    dev: AuthDevice,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    require_step_up(&ctx, &dev, Scope::Terminal)?;
    let ok = ctx.terminals.remove(&id);
    ctx.registry.audit(
        Some(dev.id()),
        "terminal.kill",
        Some(&id),
        if ok { "ok" } else { "not_found" },
        None,
    );
    Ok(Json(json!({ "removed": ok })))
}

#[derive(Deserialize)]
struct ResizeBody {
    cols: u16,
    rows: u16,
}

async fn resize(
    State(ctx): State<Arc<ApiContext>>,
    _d: AuthDevice,
    Path(id): Path<String>,
    Json(b): Json<ResizeBody>,
) -> ApiResult<Json<Value>> {
    let term = get_term(&ctx, &id)?;
    let (cols, rows) = (b.cols, b.rows);
    tokio::task::spawn_blocking(move || term.resize(cols, rows))
        .await?
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct ScrollbackQuery {
    offset: Option<usize>,
    limit: Option<usize>,
}

async fn scrollback(
    State(ctx): State<Arc<ApiContext>>,
    dev: AuthDevice,
    Path(id): Path<String>,
    Query(q): Query<ScrollbackQuery>,
) -> ApiResult<Json<Value>> {
    require_step_up(&ctx, &dev, Scope::Terminal)?;
    let t = get_term(&ctx, &id)?;
    let offset = q.offset.unwrap_or(0);
    let limit = q.limit.unwrap_or(200);
    let (lines, total) = tokio::task::spawn_blocking(move || t.scrollback(offset, limit)).await?;
    Ok(Json(json!({ "lines": lines, "total": total })))
}

async fn stream(
    State(ctx): State<Arc<ApiContext>>,
    dev: AuthDevice,
    Path(id): Path<String>,
    ws: WebSocketUpgrade,
) -> Response {
    if let Err(e) = require_step_up(&ctx, &dev, Scope::Terminal) {
        return e.into_response();
    }
    let term = match get_term(&ctx, &id) {
        Ok(t) => t,
        Err(e) => return e.into_response(),
    };
    ws.max_message_size(1024 * 1024)
        .on_upgrade(move |socket| run_stream(ctx, dev, term, socket))
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientMsg {
    Input { data: String },
    InputB64 { data: String },
    Resize { cols: u16, rows: u16 },
    Ack {},
    Ping {},
}

async fn run_stream(
    ctx: Arc<ApiContext>,
    dev: AuthDevice,
    term: Arc<Terminal>,
    mut socket: WebSocket,
) {
    let mut rx = term.subscribe();
    let snap = term.snapshot();
    let mut last_lines: Vec<Line> = snap.lines.clone();
    let mut last_version = snap.version;
    let mut msg = json!(snap);
    msg["type"] = json!("snapshot");
    if socket.send(Message::Text(msg.to_string())).await.is_err() {
        return;
    }
    let mut input_bytes: u64 = 0;
    let frame_interval = Duration::from_millis(33);
    let mut last_sent = tokio::time::Instant::now() - frame_interval;
    loop {
        tokio::select! {
            _ = dev.peer.cancel.cancelled() => {
                let _ = socket.send(Message::Close(Some(CloseFrame { code: 4403, reason: "closed by desktop".into() }))).await;
                break;
            }
            changed = rx.changed() => {
                if changed.is_err() { break; }
                // Leading + trailing coalescing: first echo after idle goes out immediately (0 ms),
                // while sustained bursts are capped at ~30 fps.
                let wait = frame_interval.saturating_sub(last_sent.elapsed());
                if !wait.is_zero() {
                    tokio::time::sleep(wait).await;
                }
                let snap = term.snapshot();
                if snap.version == last_version { continue; }
                let resized = snap.lines.len() != last_lines.len();
                let payload = if resized {
                    #[derive(serde::Serialize)]
                    struct SnapshotFrame<'a> {
                        #[serde(rename = "type")]
                        kind: &'static str,
                        #[serde(flatten)]
                        snap: &'a crate::terminal::ScreenSnapshot,
                    }
                    serde_json::to_string(&SnapshotFrame { kind: "snapshot", snap: &snap })
                        .unwrap_or_default()
                } else {
                    #[derive(serde::Serialize)]
                    struct ChangedLine<'a> {
                        y: usize,
                        line: &'a Line,
                    }
                    #[derive(serde::Serialize)]
                    #[serde(rename_all = "camelCase")]
                    struct PatchFrame<'a> {
                        #[serde(rename = "type")]
                        kind: &'static str,
                        version: u64,
                        lines: Vec<ChangedLine<'a>>,
                        cursor: &'a crate::terminal::Cursor,
                        title: &'a str,
                        alt_screen: bool,
                        application_cursor: bool,
                        bracketed_paste: bool,
                        exited: bool,
                        exit_code: Option<i32>,
                    }
                    let changed: Vec<ChangedLine<'_>> = snap.lines.iter().enumerate()
                        .filter(|(i, l)| last_lines.get(*i) != Some(*l))
                        .map(|(y, line)| ChangedLine { y, line })
                        .collect();
                    serde_json::to_string(&PatchFrame {
                        kind: "patch",
                        version: snap.version,
                        lines: changed,
                        cursor: &snap.cursor,
                        title: &snap.title,
                        alt_screen: snap.alt_screen,
                        application_cursor: snap.application_cursor,
                        bracketed_paste: snap.bracketed_paste,
                        exited: snap.exited,
                        exit_code: snap.exit_code,
                    })
                    .unwrap_or_default()
                };
                last_lines = snap.lines;
                last_version = snap.version;
                last_sent = tokio::time::Instant::now();
                if socket.send(Message::Text(payload)).await.is_err() { break; }
                if snap.exited {
                    let _ = socket.send(Message::Text(json!({ "type": "exit", "code": snap.exit_code }).to_string())).await;
                }
            }
            incoming = socket.recv() => {
                let Some(Ok(m)) = incoming else { break };
                let text = match m {
                    Message::Text(t) => t,
                    Message::Close(_) => break,
                    _ => continue,
                };
                // Re-check the grant for every input frame: an expired grant
                // stops input immediately.
                if !ctx.stepup.has_grant(dev.id(), Scope::Terminal) {
                    let _ = socket.send(Message::Text(json!({ "type": "error", "code": "step_up_required" }).to_string())).await;
                    let _ = socket.send(Message::Close(Some(CloseFrame { code: 4401, reason: "step-up expired".into() }))).await;
                    break;
                }
                match serde_json::from_str::<ClientMsg>(&text) {
                    Ok(ClientMsg::Input { data }) => {
                        input_bytes += data.len() as u64;
                        let t = term.clone();
                        let _ = tokio::task::spawn_blocking(move || t.write_input(data.as_bytes())).await;
                    }
                    Ok(ClientMsg::InputB64 { data }) => {
                        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) {
                            input_bytes += bytes.len() as u64;
                            let t = term.clone();
                            let _ = tokio::task::spawn_blocking(move || t.write_input(&bytes)).await;
                        }
                    }
                    Ok(ClientMsg::Resize { cols, rows }) => {
                        let t = term.clone();
                        let _ = tokio::task::spawn_blocking(move || t.resize(cols, rows)).await;
                    }
                    Ok(ClientMsg::Ack {}) => {}
                    Ok(ClientMsg::Ping {}) => {
                        let _ = socket.send(Message::Text(json!({ "type": "pong" }).to_string())).await;
                    }
                    Err(_) => {}
                }
            }
        }
    }
    // Terminal input content is never logged (it may contain passwords);
    // only the volume is audited.
    let mut detail = HashMap::new();
    detail.insert("inputBytes", input_bytes);
    ctx.registry.audit(
        Some(dev.id()),
        "terminal.session",
        Some(&term.id),
        "closed",
        Some(&serde_json::to_string(&detail).unwrap_or_default()),
    );
}

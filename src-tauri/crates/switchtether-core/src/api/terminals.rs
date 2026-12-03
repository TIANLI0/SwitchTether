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
    dev: AuthDevice,
    Path(id): Path<String>,
    Json(b): Json<ResizeBody>,
) -> ApiResult<Json<Value>> {
    require_step_up(&ctx, &dev, Scope::Terminal)?;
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StreamQuery {
    since_version: Option<u64>,
}

async fn stream(
    State(ctx): State<Arc<ApiContext>>,
    dev: AuthDevice,
    Path(id): Path<String>,
    Query(q): Query<StreamQuery>,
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
        .on_upgrade(move |socket| run_stream(ctx, dev, term, q.since_version, socket))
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

const STREAM_PING_INTERVAL: Duration = Duration::from_secs(20);
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

fn encode_screen_update(
    snap: &crate::terminal::ScreenSnapshot,
    last_lines: &[Line],
    force_snapshot: bool,
) -> String {
    let resized = force_snapshot || snap.lines.len() != last_lines.len();
    if resized {
        #[derive(serde::Serialize)]
        struct SnapshotFrame<'a> {
            #[serde(rename = "type")]
            kind: &'static str,
            #[serde(flatten)]
            snap: &'a crate::terminal::ScreenSnapshot,
        }
        serde_json::to_string(&SnapshotFrame {
            kind: "snapshot",
            snap,
        })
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
        let changed: Vec<ChangedLine<'_>> = snap
            .lines
            .iter()
            .enumerate()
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
    }
}

async fn run_stream(
    ctx: Arc<ApiContext>,
    dev: AuthDevice,
    term: Arc<Terminal>,
    since_version: Option<u64>,
    mut socket: WebSocket,
) {
    let mut rx = term.subscribe();
    let snap = term.snapshot();
    let mut last_lines: Vec<Line> = snap.lines.clone();
    let mut last_version = snap.version;
    // When reconnecting with the exact same screen version, send a lightweight empty patch
    // instead of resending the entire screen snapshot.
    let initial = encode_screen_update(&snap, &last_lines, since_version != Some(snap.version));
    if socket.send(Message::Text(initial)).await.is_err() {
        return;
    }
    let mut input_bytes: u64 = 0;
    let frame_interval = Duration::from_millis(33);
    let mut last_sent = tokio::time::Instant::now() - frame_interval;
    let mut pending_flush = false;
    let mut flush_at = tokio::time::Instant::now();
    let mut deadline = tokio::time::Instant::now() + STREAM_IDLE_TIMEOUT;
    let mut keepalive = tokio::time::interval_at(
        tokio::time::Instant::now() + STREAM_PING_INTERVAL,
        STREAM_PING_INTERVAL,
    );
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        let should_flush = tokio::select! {
            _ = keepalive.tick() => {
                if socket.send(Message::Ping(Vec::new())).await.is_err() {
                    break;
                }
                false
            }
            _ = tokio::time::sleep_until(deadline) => {
                let _ = socket.send(Message::Close(Some(CloseFrame { code: 4408, reason: "idle timeout".into() }))).await;
                break;
            }
            _ = dev.peer.cancel.cancelled() => {
                let _ = socket.send(Message::Close(Some(CloseFrame { code: 4403, reason: "closed by desktop".into() }))).await;
                break;
            }
            // Non-blocking frame coalescing: first echo after idle goes out immediately (0 ms),
            // sustained bursts cap at ~30 fps, and user input is never delayed behind a sleep.
            changed = rx.changed(), if !pending_flush => {
                if changed.is_err() { break; }
                let wait = frame_interval.saturating_sub(last_sent.elapsed());
                if wait.is_zero() {
                    true
                } else {
                    pending_flush = true;
                    flush_at = tokio::time::Instant::now() + wait;
                    false
                }
            }
            _ = tokio::time::sleep_until(flush_at), if pending_flush => {
                pending_flush = false;
                // Mark the latest version seen so `rx.changed()` only fires on subsequent updates.
                let _ = rx.borrow_and_update();
                true
            }
            incoming = socket.recv() => {
                let Some(Ok(m)) = incoming else { break };
                deadline = tokio::time::Instant::now() + STREAM_IDLE_TIMEOUT;
                let text = match m {
                    Message::Text(t) => t,
                    Message::Ping(p) => {
                        let _ = socket.send(Message::Pong(p)).await;
                        continue;
                    }
                    Message::Close(_) => break,
                    _ => continue,
                };
                let Ok(cmd) = serde_json::from_str::<ClientMsg>(&text) else {
                    continue;
                };
                // Re-check the grant for mutating frames (input/resize): an expired grant stops
                // control immediately without breaking read-only keepalive pings/acks.
                let needs_grant = matches!(
                    cmd,
                    ClientMsg::Input { .. } | ClientMsg::InputB64 { .. } | ClientMsg::Resize { .. }
                );
                if needs_grant && !ctx.stepup.has_grant(dev.id(), Scope::Terminal) {
                    let _ = socket.send(Message::Text(json!({ "type": "error", "code": "step_up_required" }).to_string())).await;
                    let _ = socket.send(Message::Close(Some(CloseFrame { code: 4401, reason: "step-up expired".into() }))).await;
                    break;
                }
                match cmd {
                    ClientMsg::Input { data } => {
                        input_bytes += data.len() as u64;
                        let t = term.clone();
                        let _ = tokio::task::spawn_blocking(move || t.write_input(data.as_bytes())).await;
                    }
                    ClientMsg::InputB64 { data } => {
                        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) {
                            input_bytes += bytes.len() as u64;
                            let t = term.clone();
                            let _ = tokio::task::spawn_blocking(move || t.write_input(&bytes)).await;
                        }
                    }
                    ClientMsg::Resize { cols, rows } => {
                        let t = term.clone();
                        let _ = tokio::task::spawn_blocking(move || t.resize(cols, rows)).await;
                    }
                    ClientMsg::Ack {} => {}
                    ClientMsg::Ping {} => {
                        let _ = socket.send(Message::Text(json!({ "type": "pong" }).to_string())).await;
                    }
                }
                false
            }
        };
        if !ctx.registry.is_active_fingerprint(&dev.peer.fingerprint) {
            let _ = socket
                .send(Message::Close(Some(CloseFrame {
                    code: 4403,
                    reason: "device revoked".into(),
                })))
                .await;
            break;
        }
        if should_flush {
            let snap = term.snapshot();
            if snap.version == last_version {
                continue;
            }
            let payload = encode_screen_update(&snap, &last_lines, false);
            last_lines = snap.lines;
            last_version = snap.version;
            last_sent = tokio::time::Instant::now();
            if socket.send(Message::Text(payload)).await.is_err() {
                break;
            }
            if snap.exited {
                let _ = socket
                    .send(Message::Text(
                        json!({ "type": "exit", "code": snap.exit_code }).to_string(),
                    ))
                    .await;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::{Cursor, ScreenSnapshot};

    #[test]
    fn encode_screen_update_sends_empty_patch_when_unchanged() {
        let snap = ScreenSnapshot {
            version: 7,
            cols: 80,
            rows: 24,
            cursor: Cursor {
                x: 0,
                y: 0,
                visible: true,
            },
            lines: vec![Line::default(); 24],
            title: "sh".into(),
            alt_screen: false,
            application_cursor: false,
            bracketed_paste: false,
            exited: false,
            exit_code: None,
        };
        let patch: Value =
            serde_json::from_str(&encode_screen_update(&snap, &snap.lines, false)).unwrap();
        assert_eq!(patch["type"], "patch");
        assert_eq!(patch["version"], 7);
        assert_eq!(patch["lines"].as_array().unwrap().len(), 0);

        let full: Value =
            serde_json::from_str(&encode_screen_update(&snap, &snap.lines, true)).unwrap();
        assert_eq!(full["type"], "snapshot");
        assert_eq!(full["lines"].as_array().unwrap().len(), 24);
    }
}

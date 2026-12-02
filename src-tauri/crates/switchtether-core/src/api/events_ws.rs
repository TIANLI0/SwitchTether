//! `GET /v1/events` WebSocket: replay + live event stream.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;

use super::{ApiContext, AuthDevice};
use crate::events::Replay;

pub const PING_TIMEOUT: Duration = Duration::from_secs(60);
/// How often the server pings the phone (well inside [PING_TIMEOUT] and the relay's idle limit).
pub const SERVER_PING_INTERVAL: Duration = Duration::from_secs(20);
/// Longest keepalive interval a client may ask for (`{"type":"keepalive"}`): below the relay's
/// 10 min idle limit and common NAT timeouts.
pub const MAX_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(300);
/// How long after an unanswered server Ping the socket is closed when the interval was raised.
const KEEPALIVE_GRACE: Duration = Duration::from_secs(40);
pub const CLOSE_REVOKED: u16 = 4403;
pub const CLOSE_IDLE: u16 = 4408;

/// The interval the server uses for a client's `{"type":"keepalive","intervalSec":n}`.
pub fn keepalive_interval(requested_secs: u64) -> Duration {
    Duration::from_secs(requested_secs).clamp(SERVER_PING_INTERVAL, MAX_KEEPALIVE_INTERVAL)
}

/// Silence allowed on a socket whose keepalive interval is `interval`: one Ping may go
/// unanswered for [KEEPALIVE_GRACE], and never less than [PING_TIMEOUT].
pub fn idle_timeout(interval: Duration) -> Duration {
    (interval + KEEPALIVE_GRACE).max(PING_TIMEOUT)
}

pub fn routes() -> Router<Arc<ApiContext>> {
    Router::new().route("/v1/events", get(events))
}

#[derive(Deserialize)]
struct EventsQuery {
    #[serde(default)]
    since: u64,
    epoch: Option<String>,
}

async fn events(
    State(ctx): State<Arc<ApiContext>>,
    dev: AuthDevice,
    Query(q): Query<EventsQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    ws.max_message_size(64 * 1024)
        .on_upgrade(move |socket| run(ctx, dev, q, socket))
}

async fn send_json(socket: &mut WebSocket, v: &impl serde::Serialize) -> bool {
    match serde_json::to_string(v) {
        Ok(s) => socket.send(Message::Text(s)).await.is_ok(),
        Err(_) => true,
    }
}

async fn send_frame(socket: &mut WebSocket, frame: &crate::events::EventFrame) -> bool {
    socket
        .send(Message::Text(frame.to_json().to_owned()))
        .await
        .is_ok()
}

async fn close(socket: &mut WebSocket, code: u16, reason: &'static str) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await;
}

async fn run(ctx: Arc<ApiContext>, dev: AuthDevice, q: EventsQuery, mut socket: WebSocket) {
    let device_id = dev.id().to_string();
    // While this socket lives the phone gets events directly: no push wakes for it.
    let _live = ctx.push.connected(&device_id);
    // Subscribe before reading the backlog so nothing published in between is lost;
    // duplicates are filtered by `last_sent`.
    let mut rx = ctx.events.subscribe();
    let mut last_sent = q.since;
    match ctx.events.replay(q.since, q.epoch.as_deref()) {
        Replay::Events(evs) => {
            for ev in evs.iter().filter(|e| e.visible_to(&device_id)) {
                if !send_frame(&mut socket, ev.as_ref()).await {
                    return;
                }
                last_sent = ev.seq;
            }
            if evs.is_empty() && q.epoch.is_none() {
                last_sent = ctx.events.head_seq();
            }
        }
        Replay::Resync { head_seq, reason } => {
            if !send_json(
                &mut socket,
                &json!({ "type": "resync", "epoch": ctx.events.epoch(), "headSeq": head_seq, "reason": reason }),
            )
            .await
            {
                return;
            }
            last_sent = head_seq;
        }
    }

    let mut idle = PING_TIMEOUT;
    let mut deadline = tokio::time::Instant::now() + idle;
    // Our own keepalive: a phone whose CPU sleeps cannot run its ping timer, but an incoming
    // packet wakes it long enough for its WebSocket stack to answer a Ping frame with a Pong
    // (any client does so without application code). That Pong counts as traffic below, so a
    // healthy socket survives the phone's sleep instead of being closed as idle every minute.
    let mut keepalive = tokio::time::interval_at(
        tokio::time::Instant::now() + SERVER_PING_INTERVAL,
        SERVER_PING_INTERVAL,
    );
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = keepalive.tick() => {
                if socket.send(Message::Ping(Vec::new())).await.is_err() {
                    return;
                }
            }
            _ = dev.peer.cancel.cancelled() => {
                let code = if !ctx.registry.is_active_fingerprint(&dev.peer.fingerprint) {
                    CLOSE_REVOKED
                } else {
                    1001
                };
                close(&mut socket, code, "connection closed by desktop").await;
                return;
            }
            _ = tokio::time::sleep_until(deadline) => {
                close(&mut socket, CLOSE_IDLE, "idle timeout").await;
                return;
            }
            ev = rx.recv() => match ev {
                Ok(ev) => {
                    if ev.seq <= last_sent || !ev.visible_to(&device_id) {
                        continue;
                    }
                    if !send_frame(&mut socket, ev.as_ref()).await {
                        return;
                    }
                    last_sent = ev.seq;
                }
                Err(RecvError::Lagged(_)) => {
                    // The client fell behind the broadcast buffer: tell it to resync.
                    let head = ctx.events.head_seq();
                    if !send_json(&mut socket, &json!({
                        "type": "resync", "epoch": ctx.events.epoch(), "headSeq": head, "reason": "lagged"
                    })).await {
                        return;
                    }
                    last_sent = head;
                }
                Err(RecvError::Closed) => return,
            },
            msg = socket.recv() => match msg {
                Some(Ok(Message::Text(t))) => {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) {
                        if v["type"] == "ping"
                            && !send_json(&mut socket, &json!({ "type": "pong", "ts": crate::util::now_rfc3339() })).await
                        {
                            return;
                        }
                        // The phone picks a longer interval while nobody looks at it (fewer
                        // radio wake-ups) and the default again when the app is in use.
                        if v["type"] == "keepalive" {
                            if let Some(secs) = v["intervalSec"].as_u64() {
                                let interval = keepalive_interval(secs);
                                idle = idle_timeout(interval);
                                keepalive = tokio::time::interval_at(
                                    tokio::time::Instant::now() + interval,
                                    interval,
                                );
                                keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                                if !send_json(&mut socket, &json!({ "type": "keepalive", "intervalSec": interval.as_secs() })).await {
                                    return;
                                }
                            }
                        }
                    }
                    deadline = tokio::time::Instant::now() + idle;
                }
                Some(Ok(Message::Ping(p))) => {
                    deadline = tokio::time::Instant::now() + idle;
                    let _ = socket.send(Message::Pong(p)).await;
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return,
                Some(Ok(_)) => {
                    deadline = tokio::time::Instant::now() + idle;
                }
            }
        }
        // Defense in depth: a revoked device must not keep receiving events
        // even if the cancellation signal was missed.
        if !ctx.registry.is_active_fingerprint(&dev.peer.fingerprint) {
            close(&mut socket, CLOSE_REVOKED, "device revoked").await;
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keepalive_interval_is_clamped() {
        assert_eq!(keepalive_interval(0), SERVER_PING_INTERVAL);
        assert_eq!(keepalive_interval(75), Duration::from_secs(75));
        assert_eq!(keepalive_interval(86_400), MAX_KEEPALIVE_INTERVAL);
    }

    #[test]
    fn idle_timeout_outlasts_one_interval() {
        assert_eq!(idle_timeout(SERVER_PING_INTERVAL), PING_TIMEOUT);
        for secs in [20, 75, 240, 300] {
            let interval = Duration::from_secs(secs);
            assert!(idle_timeout(interval) > interval);
        }
    }
}

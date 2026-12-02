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
#[serde(rename_all = "camelCase")]
struct EventsQuery {
    #[serde(default)]
    since: u64,
    epoch: Option<String>,
    /// `textDelta=1`: the client rebuilds streaming text from appended parts (§6).
    #[serde(default)]
    text_delta: Option<String>,
}

/// Most streaming events one socket remembers the text of (a few run at once in practice).
const MAX_DELTA_EVENTS: usize = 64;

/// Per-socket encoder of streaming `session.event` frames as text deltas (docs/PROTOCOL.md §6).
///
/// A streaming update repeats the whole text written so far, so a long reply costs
/// quadratically many bytes — too much for a relay on a slow link, where the reply then shows
/// up in jumps. For a client that asked for it, an update whose text extends the text this
/// socket last sent for the same event carries only the appended part: `data.text` is replaced
/// by `data.textAppend` plus `data.textFrom`, the length of the text it extends in UTF-16 code
/// units. Every other field is sent as is, and the final (`streaming: false`) frame always
/// carries the full text, so a client that cannot apply a delta is corrected at the end.
#[derive(Default)]
pub struct TextDeltaEncoder {
    last: std::collections::HashMap<String, String>,
}

impl TextDeltaEncoder {
    /// The frame to send instead of `frame`'s own JSON, or `None` to send it unchanged.
    pub fn encode(&mut self, frame: &crate::events::EventFrame) -> Option<String> {
        if frame.topic != "session.event" {
            return None;
        }
        let d = &frame.data;
        let id = d["id"].as_str()?;
        let text = match (d["streaming"].as_bool(), d["data"]["text"].as_str()) {
            (Some(true), Some(text)) => text,
            _ => {
                self.last.remove(id);
                return None;
            }
        };
        if self.last.len() >= MAX_DELTA_EVENTS && !self.last.contains_key(id) {
            self.last.clear();
        }
        let prev = self.last.insert(id.to_string(), text.to_string())?;
        if prev.is_empty() || !text.starts_with(prev.as_str()) {
            return None;
        }
        let mut data = d.clone();
        let inner = data.get_mut("data")?.as_object_mut()?;
        inner.remove("text");
        inner.insert("textAppend".into(), json!(&text[prev.len()..]));
        inner.insert("textFrom".into(), json!(prev.encode_utf16().count()));
        serde_json::to_string(&json!({
            "type": frame.frame_type,
            "seq": frame.seq,
            "epoch": frame.epoch,
            "ts": frame.ts,
            "topic": frame.topic,
            "data": data,
        }))
        .ok()
    }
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

async fn send_frame(
    socket: &mut WebSocket,
    frame: &crate::events::EventFrame,
    deltas: &mut Option<TextDeltaEncoder>,
) -> bool {
    let text = deltas
        .as_mut()
        .and_then(|d| d.encode(frame))
        .unwrap_or_else(|| frame.to_json().to_owned());
    socket.send(Message::Text(text)).await.is_ok()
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
    let mut deltas = (q.text_delta.as_deref() == Some("1")).then(TextDeltaEncoder::default);
    match ctx.events.replay(q.since, q.epoch.as_deref()) {
        Replay::Events(evs) => {
            for ev in evs.iter().filter(|e| e.visible_to(&device_id)) {
                if !send_frame(&mut socket, ev.as_ref(), &mut deltas).await {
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
                    if !send_frame(&mut socket, ev.as_ref(), &mut deltas).await {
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

    fn frame(seq: u64, id: &str, streaming: bool, text: &str) -> crate::events::EventFrame {
        let bus = crate::events::EventBus::new(64);
        let mut rx = bus.subscribe();
        bus.publish(
            "session.event",
            json!({ "id": id, "seq": 3, "kind": "assistant_message", "streaming": streaming,
                    "data": { "text": text, "format": "markdown" } }),
        );
        let mut f = (*rx.try_recv().unwrap()).clone();
        f.seq = seq;
        f
    }

    #[test]
    fn streaming_text_is_sent_as_appended_parts() {
        let mut enc = TextDeltaEncoder::default();
        // The first frame of an event carries the full text.
        assert!(enc.encode(&frame(1, "e1", true, "Hello")).is_none());
        let delta: serde_json::Value =
            serde_json::from_str(&enc.encode(&frame(2, "e1", true, "Hello, wörld")).unwrap())
                .unwrap();
        assert_eq!(delta["type"], "event");
        assert_eq!(delta["seq"], 2);
        assert_eq!(delta["data"]["id"], "e1");
        assert_eq!(delta["data"]["streaming"], true);
        assert_eq!(delta["data"]["data"]["format"], "markdown");
        assert_eq!(delta["data"]["data"]["textAppend"], ", wörld");
        assert_eq!(delta["data"]["data"]["textFrom"], 5);
        assert!(delta["data"]["data"].get("text").is_none());
        // textFrom counts UTF-16 code units (an emoji is two).
        let delta: serde_json::Value = serde_json::from_str(
            &enc.encode(&frame(3, "e1", true, "Hello, wörld 🌍!"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(delta["data"]["data"]["textFrom"], 12);
        assert_eq!(delta["data"]["data"]["textAppend"], " 🌍!");
        // Text that does not extend the last one is sent in full.
        assert!(enc.encode(&frame(4, "e1", true, "Rewritten")).is_none());
        // The final frame is always full, and forgets the event.
        assert!(enc
            .encode(&frame(5, "e1", false, "Rewritten and done"))
            .is_none());
        assert!(enc
            .encode(&frame(6, "e1", true, "Rewritten and done!"))
            .is_none());
    }

    #[test]
    fn text_delta_fixture() {
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../protocol/fixtures");
        let doc: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(root.join("events_text_delta.json")).unwrap(),
        )
        .unwrap();
        let mut enc = TextDeltaEncoder::default();
        for f in doc["frames"].as_array().unwrap() {
            let e = &f["event"];
            let bus = crate::events::EventBus::new(64);
            let mut rx = bus.subscribe();
            bus.publish(e["topic"].as_str().unwrap(), e["data"].clone());
            let mut frame = (*rx.try_recv().unwrap()).clone();
            frame.seq = e["seq"].as_u64().unwrap();
            frame.epoch = e["epoch"].as_str().unwrap().into();
            frame.ts = e["ts"].as_str().unwrap().into();
            let wire = enc
                .encode(&frame)
                .map(|s| serde_json::from_str::<serde_json::Value>(&s).unwrap());
            if f["wire"].is_null() {
                assert!(
                    wire.is_none(),
                    "frame {} should be sent unchanged",
                    e["seq"]
                );
            } else {
                assert_eq!(wire.as_ref(), Some(&f["wire"]), "frame {}", e["seq"]);
            }
        }
    }

    #[test]
    fn other_frames_are_untouched() {
        let mut enc = TextDeltaEncoder::default();
        let mut f = frame(1, "e1", true, "abc");
        f.topic = "session.upserted".into();
        assert!(enc.encode(&f).is_none());
        assert!(enc.encode(&f).is_none());
    }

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

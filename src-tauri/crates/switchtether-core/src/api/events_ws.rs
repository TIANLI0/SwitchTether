//! `GET /v1/events` WebSocket: replay + live event stream.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use futures::SinkExt;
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
const MAX_SUBSCRIBED_SESSIONS: usize = 64;
const MAX_SUBSCRIBED_TOPICS: usize = 32;
const REPLAY_FLUSH_BATCH: usize = 32;

/// Optional per-socket event filter negotiated with `{"type":"subscribe", ...}`.
///
/// Default (no `subscribe` sent): deliver every event, matching the v1 baseline.
#[derive(Default, Debug, Clone)]
pub struct EventSubscription {
    pub session_ids: Option<HashSet<String>>,
    /// When set, `streaming: true` `session.event` frames are delivered only for these sessions,
    /// while final (`streaming: false`) frames still arrive for all sessions so notifications and
    /// live status stay lossless.
    pub stream_session_ids: Option<HashSet<String>>,
    pub topics: Option<HashSet<String>>,
    pub main_scope_only: bool,
}

impl EventSubscription {
    pub fn apply(&mut self, msg: &serde_json::Value) {
        if let Some(v) = msg.get("sessionIds") {
            if v.is_null() {
                self.session_ids = None;
            } else if let Some(arr) = v.as_array() {
                let set = arr
                    .iter()
                    .filter_map(|x| x.as_str())
                    .filter(|s| !s.is_empty() && s.len() <= 128)
                    .take(MAX_SUBSCRIBED_SESSIONS)
                    .map(str::to_string)
                    .collect();
                self.session_ids = Some(set);
            }
        }
        if let Some(v) = msg.get("streamSessionIds") {
            if v.is_null() {
                self.stream_session_ids = None;
            } else if let Some(arr) = v.as_array() {
                let set = arr
                    .iter()
                    .filter_map(|x| x.as_str())
                    .filter(|s| !s.is_empty() && s.len() <= 128)
                    .take(MAX_SUBSCRIBED_SESSIONS)
                    .map(str::to_string)
                    .collect();
                self.stream_session_ids = Some(set);
            }
        }
        if let Some(v) = msg.get("topics") {
            if v.is_null() {
                self.topics = None;
            } else if let Some(arr) = v.as_array() {
                let set = arr
                    .iter()
                    .filter_map(|x| x.as_str())
                    .filter(|s| !s.is_empty() && s.len() <= 64)
                    .take(MAX_SUBSCRIBED_TOPICS)
                    .map(str::to_string)
                    .collect();
                self.topics = Some(set);
            }
        }
        if let Some(scope) = msg.get("scope").and_then(|v| v.as_str()) {
            match scope {
                "main" => self.main_scope_only = true,
                "all" => self.main_scope_only = false,
                _ => {}
            }
        }
    }

    pub fn matches(&self, frame: &crate::events::EventFrame) -> bool {
        // Security/lifecycle signals are never filtered out.
        if matches!(frame.topic.as_str(), "device.revoked" | "server.shutdown") {
            return true;
        }
        if let Some(topics) = &self.topics {
            if !topics.contains(&frame.topic) {
                return false;
            }
        }
        if frame.topic == "session.event" {
            let sid = frame.data["sessionId"].as_str().unwrap_or("");
            if let Some(sessions) = &self.session_ids {
                if !sessions.contains(sid) {
                    return false;
                }
            }
            if let Some(stream_sessions) = &self.stream_session_ids {
                if frame.data["streaming"].as_bool() == Some(true) && !stream_sessions.contains(sid)
                {
                    return false;
                }
            }
            if self.main_scope_only {
                let has_parent = frame
                    .data
                    .get("parentId")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.is_empty());
                if has_parent {
                    let kind = frame.data["kind"].as_str().unwrap_or("");
                    if !matches!(
                        kind,
                        "subagent" | "approval_request" | "approval_resolved" | "question"
                    ) {
                        return false;
                    }
                }
            }
        }
        true
    }

    fn ack_json(&self) -> serde_json::Value {
        let session_ids = self.session_ids.as_ref().map(|s| {
            let mut v: Vec<&str> = s.iter().map(String::as_str).collect();
            v.sort_unstable();
            v
        });
        let stream_session_ids = self.stream_session_ids.as_ref().map(|s| {
            let mut v: Vec<&str> = s.iter().map(String::as_str).collect();
            v.sort_unstable();
            v
        });
        let topics = self.topics.as_ref().map(|t| {
            let mut v: Vec<&str> = t.iter().map(String::as_str).collect();
            v.sort_unstable();
            v
        });
        json!({
            "type": "subscribed",
            "sessionIds": session_ids,
            "streamSessionIds": stream_session_ids,
            "topics": topics,
            "scope": if self.main_scope_only { "main" } else { "all" },
        })
    }
}

/// Per-socket encoder of streaming `session.event` frames as text deltas (docs/PROTOCOL.md §6).
///
/// A streaming update repeats the whole text written so far, so a long reply costs
/// quadratically many bytes — too much for a relay on a slow link, where the reply then shows
/// up in jumps. For a client that asked for it, an update whose text extends the text this
/// socket last sent for the same event carries only the appended part: `data.text` is replaced
/// by `data.textAppend` plus `data.textFrom`, the length of the text it extends in UTF-16 code
/// units. Every other field is sent as is, and the final (`streaming: false`) frame always
/// carries the full text, so a client that cannot apply a delta is corrected at the end.
struct DeltaState {
    text: String,
    utf16_len: usize,
    tick: u64,
}

#[derive(Default)]
pub struct TextDeltaEncoder {
    last: HashMap<String, DeltaState>,
    clock: u64,
}

/// Zero-clone serializer for the inner `data` object of a streaming `session.event`:
/// skips `"text"` and emits `"textAppend"` + `"textFrom"` directly.
struct DeltaInner<'a> {
    map: &'a serde_json::Map<String, serde_json::Value>,
    text_append: &'a str,
    text_from: usize,
}

impl serde::Serialize for DeltaInner<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let len = self.map.len().saturating_sub(1) + 2;
        let mut m = serializer.serialize_map(Some(len))?;
        for (k, v) in self.map {
            if k != "text" {
                m.serialize_entry(k, v)?;
            }
        }
        m.serialize_entry("textAppend", self.text_append)?;
        m.serialize_entry("textFrom", &self.text_from)?;
        m.end()
    }
}

/// Zero-clone serializer for the `AgentEvent` object of a streaming `session.event`,
/// replacing `"data"` with [`DeltaInner`].
struct DeltaEvent<'a> {
    map: &'a serde_json::Map<String, serde_json::Value>,
    inner: DeltaInner<'a>,
}

impl serde::Serialize for DeltaEvent<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut m = serializer.serialize_map(Some(self.map.len()))?;
        for (k, v) in self.map {
            if k == "data" {
                m.serialize_entry(k, &self.inner)?;
            } else {
                m.serialize_entry(k, v)?;
            }
        }
        m.end()
    }
}

#[derive(serde::Serialize)]
struct DeltaFrame<'a> {
    #[serde(rename = "type")]
    frame_type: &'static str,
    seq: u64,
    epoch: &'a str,
    ts: &'a str,
    topic: &'a str,
    data: DeltaEvent<'a>,
}

impl TextDeltaEncoder {
    /// The frame to send instead of `frame`'s own JSON, or `None` to send it unchanged.
    pub fn encode(&mut self, frame: &crate::events::EventFrame) -> Option<String> {
        if frame.topic != "session.event" {
            return None;
        }
        let d = frame.data.as_object()?;
        let id = d.get("id")?.as_str()?;
        let inner_map = d.get("data")?.as_object()?;
        let text = match (
            d.get("streaming").and_then(|v| v.as_bool()),
            inner_map.get("text").and_then(|v| v.as_str()),
        ) {
            (Some(true), Some(text)) => text,
            _ => {
                self.last.remove(id);
                return None;
            }
        };
        if self.last.len() >= MAX_DELTA_EVENTS && !self.last.contains_key(id) {
            if let Some(oldest_key) = self
                .last
                .iter()
                .min_by_key(|(_, st)| st.tick)
                .map(|(k, _)| k.clone())
            {
                self.last.remove(&oldest_key);
            }
        }
        self.clock = self.clock.wrapping_add(1);
        let tick = self.clock;
        if let Some(prev) = self.last.get_mut(id) {
            prev.tick = tick;
            if !prev.text.is_empty() && text.starts_with(prev.text.as_str()) {
                let suffix = &text[prev.text.len()..];
                let text_from = prev.utf16_len;
                prev.text.push_str(suffix);
                prev.utf16_len += suffix.encode_utf16().count();
                let wire = DeltaFrame {
                    frame_type: frame.frame_type,
                    seq: frame.seq,
                    epoch: &frame.epoch,
                    ts: &frame.ts,
                    topic: &frame.topic,
                    data: DeltaEvent {
                        map: d,
                        inner: DeltaInner {
                            map: inner_map,
                            text_append: suffix,
                            text_from,
                        },
                    },
                };
                return serde_json::to_string(&wire).ok();
            }
            prev.text.clear();
            prev.text.push_str(text);
            prev.utf16_len = text.encode_utf16().count();
            return None;
        }
        self.last.insert(
            id.to_string(),
            DeltaState {
                text: text.to_string(),
                utf16_len: text.encode_utf16().count(),
                tick,
            },
        );
        None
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

fn encode_frame_text(
    frame: &crate::events::EventFrame,
    deltas: &mut Option<TextDeltaEncoder>,
) -> String {
    deltas
        .as_mut()
        .and_then(|d| d.encode(frame))
        .unwrap_or_else(|| frame.to_json().to_owned())
}

async fn send_frame(
    socket: &mut WebSocket,
    frame: &crate::events::EventFrame,
    deltas: &mut Option<TextDeltaEncoder>,
) -> bool {
    let text = encode_frame_text(frame, deltas);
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
    let mut subscription = EventSubscription::default();
    match ctx.events.replay(q.since, q.epoch.as_deref()) {
        Replay::Events(evs) => {
            // Batch-feed replayed frames and flush periodically for fast TCP/TLS catch-up.
            let mut buffered = 0usize;
            for ev in evs.iter().filter(|e| e.visible_to(&device_id)) {
                let text = encode_frame_text(ev.as_ref(), &mut deltas);
                if socket.feed(Message::Text(text)).await.is_err() {
                    return;
                }
                buffered += 1;
                if buffered >= REPLAY_FLUSH_BATCH {
                    if socket.flush().await.is_err() {
                        return;
                    }
                    buffered = 0;
                }
                last_sent = ev.seq;
            }
            if buffered > 0 && socket.flush().await.is_err() {
                return;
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
                    last_sent = ev.seq;
                    if !subscription.matches(ev.as_ref()) {
                        continue;
                    }
                    if !send_frame(&mut socket, ev.as_ref(), &mut deltas).await {
                        return;
                    }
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
                        if v["type"] == "subscribe" {
                            subscription.apply(&v);
                            if !send_json(&mut socket, &subscription.ack_json()).await {
                                return;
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

    #[test]
    fn delta_encoder_evicts_least_recently_used_entry() {
        let mut enc = TextDeltaEncoder::default();
        // Fill to capacity; e0 is touched first, then refreshed so e1 becomes the stalest.
        for i in 0..MAX_DELTA_EVENTS {
            assert!(enc
                .encode(&frame(i as u64, &format!("e{i}"), true, "a"))
                .is_none());
        }
        // Refresh e0 so e1 is now the oldest.
        assert!(enc.encode(&frame(100, "e0", true, "ab")).is_some());
        // Insert one more event: e1 should be evicted, while e0 keeps producing deltas.
        assert!(enc.encode(&frame(101, "e-new", true, "x")).is_none());
        assert!(enc.encode(&frame(102, "e0", true, "abc")).is_some());
        assert!(enc.encode(&frame(103, "e1", true, "ab")).is_none());
    }

    #[test]
    fn subscription_filters_sessions_topics_and_main_scope() {
        let bus = crate::events::EventBus::new(16);
        let mut rx = bus.subscribe();
        let mut make = |topic: &str, data: serde_json::Value| {
            bus.publish(topic, data);
            (*rx.try_recv().unwrap()).clone()
        };

        let mut sub = EventSubscription::default();
        let s1_ev = make(
            "session.event",
            json!({ "id": "1", "sessionId": "s1", "kind": "assistant_message", "parentId": null }),
        );
        let s2_ev = make(
            "session.event",
            json!({ "id": "2", "sessionId": "s2", "kind": "assistant_message", "parentId": null }),
        );
        let nested_tool = make(
            "session.event",
            json!({ "id": "3", "sessionId": "s1", "kind": "tool_call", "parentId": "sa:1" }),
        );
        let nested_approval = make(
            "session.event",
            json!({ "id": "4", "sessionId": "s1", "kind": "approval_request", "parentId": "sa:1" }),
        );
        let upserted = make("session.upserted", json!({ "id": "s2" }));
        let revoked = make("device.revoked", json!({ "deviceId": "d1" }));

        // Default passes everything.
        assert!(sub.matches(&s1_ev));
        assert!(sub.matches(&s2_ev));
        assert!(sub.matches(&nested_tool));

        sub.apply(&json!({ "type": "subscribe", "sessionIds": ["s1"], "scope": "main" }));
        assert!(sub.matches(&s1_ev));
        assert!(!sub.matches(&s2_ev));
        assert!(!sub.matches(&nested_tool));
        assert!(sub.matches(&nested_approval));
        // Non-session.event topics remain enabled unless filtered by `topics`.
        assert!(sub.matches(&upserted));

        sub.apply(&json!({ "type": "subscribe", "topics": ["session.event"] }));
        assert!(!sub.matches(&upserted));
        // Security/lifecycle events are never filtered out.
        assert!(sub.matches(&revoked));

        // Reset filters with null / "all".
        sub.apply(
            &json!({ "type": "subscribe", "sessionIds": null, "topics": null, "scope": "all" }),
        );
        assert!(sub.matches(&s2_ev));
        assert!(sub.matches(&nested_tool));
        assert!(sub.matches(&upserted));

        // streamSessionIds filters only streaming: true frames, keeping final frames lossless.
        let s2_streaming = make(
            "session.event",
            json!({ "id": "5", "sessionId": "s2", "kind": "assistant_message", "streaming": true }),
        );
        let s2_final = make(
            "session.event",
            json!({ "id": "5", "sessionId": "s2", "kind": "assistant_message", "streaming": false }),
        );
        sub.apply(&json!({ "type": "subscribe", "streamSessionIds": ["s1"] }));
        assert!(!sub.matches(&s2_streaming));
        assert!(sub.matches(&s2_final));
    }
}

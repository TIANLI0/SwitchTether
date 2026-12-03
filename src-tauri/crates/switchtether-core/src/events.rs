//! Sequenced event bus with bounded replay.
//!
//! Every event gets a strictly increasing `seq` within an `epoch` (random per
//! process start). Reconnecting clients send their last seen `seq`/`epoch`; if
//! the gap is still in the ring buffer they receive the missed events, otherwise
//! a `resync` instruction tells them to refetch state over REST.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::broadcast;

pub const DEFAULT_CAPACITY: usize = 10_000;
/// Soft heap budget for retained ring frames (keeps at least `MIN_RETAINED` recent frames
/// even if individual frames are large, so idle tray memory stays bounded after heavy streams).
pub const DEFAULT_MAX_BYTES: usize = 8 * 1024 * 1024;
const MIN_RETAINED: usize = 16;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventFrame {
    #[serde(rename = "type")]
    pub frame_type: &'static str,
    pub seq: u64,
    pub epoch: String,
    pub ts: String,
    pub topic: String,
    pub data: Value,
    /// When set, only this device receives the event.
    #[serde(skip)]
    pub device_id: Option<String>,
    /// Cached JSON encoding shared across all subscribed WebSocket clients.
    #[serde(skip)]
    serialized: OnceLock<String>,
}

impl Clone for EventFrame {
    fn clone(&self) -> Self {
        let serialized = OnceLock::new();
        if let Some(s) = self.serialized.get() {
            let _ = serialized.set(s.clone());
        }
        Self {
            frame_type: self.frame_type,
            seq: self.seq,
            epoch: self.epoch.clone(),
            ts: self.ts.clone(),
            topic: self.topic.clone(),
            data: self.data.clone(),
            device_id: self.device_id.clone(),
            serialized,
        }
    }
}

impl PartialEq for EventFrame {
    fn eq(&self, other: &Self) -> bool {
        self.frame_type == other.frame_type
            && self.seq == other.seq
            && self.epoch == other.epoch
            && self.ts == other.ts
            && self.topic == other.topic
            && self.data == other.data
            && self.device_id == other.device_id
    }
}

impl EventFrame {
    pub fn visible_to(&self, device_id: &str) -> bool {
        self.device_id.as_deref().is_none_or(|d| d == device_id)
    }

    /// JSON wire encoding, computed at most once and reused across all connected clients.
    pub fn to_json(&self) -> &str {
        self.serialized
            .get_or_init(|| serde_json::to_string(self).unwrap_or_default())
    }
}

fn approx_value_bytes(v: &Value) -> usize {
    match v {
        Value::Null | Value::Bool(_) | Value::Number(_) => 16,
        Value::String(s) => 24 + s.len(),
        Value::Array(a) => 24 + a.iter().map(approx_value_bytes).sum::<usize>(),
        Value::Object(m) => {
            48 + m
                .iter()
                .map(|(k, v)| 24 + k.len() + approx_value_bytes(v))
                .sum::<usize>()
        }
    }
}

pub enum Replay {
    Events(Vec<Arc<EventFrame>>),
    /// The client must refetch state; `head_seq` is the current head.
    Resync {
        head_seq: u64,
        reason: &'static str,
    },
}

struct RingSlot {
    seq: u64,
    /// `None` when a `streaming: true` frame was superseded by a newer frame for the same
    /// `(session_id, event_id)`. Clearing its payload immediately frees memory and keeps long
    /// streaming replies from evicting other sessions' approvals/status events out of the replay ring.
    entry: Option<(Arc<EventFrame>, usize)>,
}

struct Inner {
    next_seq: u64,
    /// Highest `seq` genuinely evicted by capacity or byte budget (never advanced by superseded
    /// streaming frames, whose replacement lives at a higher `seq` in the ring).
    evicted_through: u64,
    ring: VecDeque<RingSlot>,
    live_count: usize,
    ring_bytes: usize,
    /// Latest `streaming: true` slot seq per `(session_id, event_id)`.
    streaming_slots: HashMap<(String, String), u64>,
}

pub struct EventBus {
    epoch: String,
    capacity: usize,
    max_bytes: usize,
    inner: Mutex<Inner>,
    tx: broadcast::Sender<Arc<EventFrame>>,
}

impl EventBus {
    pub fn new(capacity: usize) -> Arc<Self> {
        Self::with_limits(capacity, DEFAULT_MAX_BYTES)
    }

    pub fn with_limits(capacity: usize, max_bytes: usize) -> Arc<Self> {
        let (tx, _) = broadcast::channel(1024);
        Arc::new(Self {
            epoch: crate::util::new_id(),
            capacity: capacity.max(MIN_RETAINED),
            max_bytes: max_bytes.max(64 * 1024),
            inner: Mutex::new(Inner {
                next_seq: 1,
                evicted_through: 0,
                ring: VecDeque::new(),
                live_count: 0,
                ring_bytes: 0,
                streaming_slots: HashMap::new(),
            }),
            tx,
        })
    }

    pub fn epoch(&self) -> &str {
        &self.epoch
    }

    pub fn head_seq(&self) -> u64 {
        self.inner.lock().next_seq - 1
    }

    pub fn publish(&self, topic: impl Into<String>, data: Value) -> u64 {
        self.publish_inner(topic.into(), data, None, None)
    }

    pub fn publish_to(&self, device_id: &str, topic: impl Into<String>, data: Value) -> u64 {
        self.publish_inner(topic.into(), data, Some(device_id.to_string()), None)
    }

    /// Publish a `session.event` frame. Streaming updates go out at once, one frame per update:
    /// the phone renders the reply as it is written. Sockets that asked for text deltas
    /// (docs/PROTOCOL.md §6) receive only the appended text, so long replies stay cheap.
    /// In the replay ring, a newer frame for the same streaming event supersedes the previous
    /// intermediate snapshot so heavy streaming never evicts other sessions' events.
    pub fn publish_session_event(
        self: &Arc<Self>,
        session_id: &str,
        event_id: &str,
        streaming: bool,
        data: Value,
    ) {
        self.publish_inner(
            "session.event".into(),
            data,
            None,
            Some((session_id, event_id, streaming)),
        );
    }

    fn publish_inner(
        &self,
        topic: String,
        data: Value,
        device_id: Option<String>,
        stream_meta: Option<(&str, &str, bool)>,
    ) -> u64 {
        // Sequence assignment and broadcast happen under the same lock so the
        // broadcast order always equals seq order.
        let approx = 128 + topic.len() + approx_value_bytes(&data);
        let mut inner = self.inner.lock();
        let seq = inner.next_seq;
        inner.next_seq += 1;
        let frame = Arc::new(EventFrame {
            frame_type: "event",
            seq,
            epoch: self.epoch.clone(),
            ts: crate::util::now_rfc3339(),
            topic,
            data,
            device_id,
            serialized: OnceLock::new(),
        });

        if let Some((sid, eid, streaming)) = stream_meta {
            let key = (sid.to_string(), eid.to_string());
            let prev_seq = if streaming {
                inner.streaming_slots.insert(key, seq)
            } else {
                inner.streaming_slots.remove(&key)
            };
            if let Some(old_seq) = prev_seq {
                let idx = inner.ring.partition_point(|s| s.seq < old_seq);
                if let Some(slot) = inner.ring.get_mut(idx) {
                    if slot.seq == old_seq {
                        if let Some((_, old_bytes)) = slot.entry.take() {
                            inner.ring_bytes = inner.ring_bytes.saturating_sub(old_bytes);
                            inner.live_count = inner.live_count.saturating_sub(1);
                        }
                    }
                }
            }
        }

        inner.ring.push_back(RingSlot {
            seq,
            entry: Some((frame.clone(), approx)),
        });
        inner.live_count += 1;
        inner.ring_bytes += approx;

        while inner.ring.front().is_some_and(|s| s.entry.is_none()) {
            inner.ring.pop_front();
        }
        while inner.live_count > self.capacity
            || (inner.ring_bytes > self.max_bytes && inner.live_count > MIN_RETAINED)
        {
            if let Some(slot) = inner.ring.pop_front() {
                if let Some((_, bytes)) = slot.entry {
                    inner.evicted_through = inner.evicted_through.max(slot.seq);
                    inner.ring_bytes = inner.ring_bytes.saturating_sub(bytes);
                    inner.live_count = inner.live_count.saturating_sub(1);
                }
            } else {
                break;
            }
            while inner.ring.front().is_some_and(|s| s.entry.is_none()) {
                inner.ring.pop_front();
            }
        }
        // Keep tombstone overhead bounded when a long stream runs interleaved with other events.
        if inner.ring.len() > self.capacity.saturating_mul(2) && inner.live_count <= self.capacity {
            inner.ring.retain(|s| s.entry.is_some());
        }
        if inner.streaming_slots.len() > 256 {
            let floor = inner.evicted_through;
            inner.streaming_slots.retain(|_, s| *s > floor);
        }
        let _ = self.tx.send(frame);
        seq
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<EventFrame>> {
        self.tx.subscribe()
    }

    /// Events after `since` for a client that last saw `epoch`.
    pub fn replay(&self, since: u64, epoch: Option<&str>) -> Replay {
        let inner = self.inner.lock();
        let head = inner.next_seq - 1;
        if let Some(e) = epoch {
            if e != self.epoch {
                return Replay::Resync {
                    head_seq: head,
                    reason: "epoch_changed",
                };
            }
        } else if since > 0 {
            return Replay::Resync {
                head_seq: head,
                reason: "epoch_changed",
            };
        }
        if since >= head {
            return Replay::Events(Vec::new());
        }
        if since < inner.evicted_through {
            return Replay::Resync {
                head_seq: head,
                reason: "gap",
            };
        }
        let start = inner.ring.partition_point(|s| s.seq <= since);
        Replay::Events(
            inner
                .ring
                .iter()
                .skip(start)
                .filter_map(|s| s.entry.as_ref().map(|(f, _)| f.clone()))
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sequence_and_replay() {
        let bus = EventBus::new(16);
        let epoch = bus.epoch().to_string();
        for i in 0..5 {
            bus.publish("t", json!({ "i": i }));
        }
        assert_eq!(bus.head_seq(), 5);
        match bus.replay(2, Some(&epoch)) {
            Replay::Events(ev) => {
                assert_eq!(ev.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![3, 4, 5])
            }
            _ => panic!(),
        }
        assert!(matches!(bus.replay(5, Some(&epoch)), Replay::Events(v) if v.is_empty()));
        assert!(matches!(
            bus.replay(2, Some("other")),
            Replay::Resync {
                reason: "epoch_changed",
                ..
            }
        ));
        // fresh client (since=0, no epoch) gets the retained backlog
        assert!(matches!(bus.replay(0, None), Replay::Events(v) if v.len() == 5));
    }

    #[test]
    fn gap_forces_resync() {
        let bus = EventBus::new(16);
        let epoch = bus.epoch().to_string();
        for _ in 0..40 {
            bus.publish("t", json!(null));
        }
        assert!(matches!(
            bus.replay(3, Some(&epoch)),
            Replay::Resync {
                reason: "gap",
                head_seq: 40
            }
        ));
        assert!(matches!(bus.replay(30, Some(&epoch)), Replay::Events(v) if v.len() == 10));
    }

    #[test]
    fn device_scoped_events() {
        let bus = EventBus::new(16);
        bus.publish_to("a", "cmd", json!(1));
        let Replay::Events(ev) = bus.replay(0, None) else {
            panic!()
        };
        assert!(ev[0].visible_to("a"));
        assert!(!ev[0].visible_to("b"));
    }

    #[tokio::test]
    async fn live_subscription_in_order() {
        let bus = EventBus::new(16);
        let mut rx = bus.subscribe();
        bus.publish("x", json!(1));
        bus.publish("y", json!(2));
        assert_eq!(rx.recv().await.unwrap().seq, 1);
        assert_eq!(rx.recv().await.unwrap().seq, 2);
    }

    #[test]
    fn byte_budget_evicts_oversized_ring_but_keeps_recent() {
        let bus = EventBus::with_limits(1000, 64 * 1024);
        let big = "x".repeat(8 * 1024);
        for i in 0..40 {
            bus.publish("t", json!({ "i": i, "text": big }));
        }
        let epoch = bus.epoch().to_string();
        // Oldest entries were evicted by the byte budget.
        assert!(matches!(
            bus.replay(1, Some(&epoch)),
            Replay::Resync { reason: "gap", .. }
        ));
        // At least MIN_RETAINED recent entries are still replayable.
        match bus.replay(40 - MIN_RETAINED as u64, Some(&epoch)) {
            Replay::Events(v) => assert_eq!(v.len(), MIN_RETAINED),
            _ => panic!("expected recent events to be retained"),
        }
    }

    #[tokio::test]
    async fn streaming_events_are_published_immediately() {
        let bus = EventBus::new(64);
        let mut rx = bus.subscribe();
        for n in 0..20 {
            bus.publish_session_event("s1", "e1", true, json!({ "n": n, "streaming": true }));
        }
        bus.publish_session_event("s1", "e1", false, json!({ "n": 20, "streaming": false }));
        for n in 0..=20 {
            assert_eq!(rx.try_recv().unwrap().data["n"], n);
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn streaming_supersedes_old_snapshots_without_evicting_other_events() {
        let bus = EventBus::with_limits(32, 64 * 1024);
        let epoch = bus.epoch().to_string();
        let approval_seq = bus.publish("session.event", json!({ "kind": "approval_request" }));
        // Emit 100 growing snapshots totaling ~500 KiB (> 64 KiB budget) for one streaming event.
        let mut text = String::new();
        for n in 0..100 {
            text.push_str(&format!("chunk-{n:03}-{}", "a".repeat(90)));
            bus.publish_session_event(
                "s1",
                "msg1",
                true,
                json!({ "id": "msg1", "streaming": true, "data": { "text": text } }),
            );
        }
        bus.publish_session_event(
            "s1",
            "msg1",
            false,
            json!({ "id": "msg1", "streaming": false, "data": { "text": text } }),
        );
        // Replay from seq 0 must still include the earlier approval AND only the final message.
        match bus.replay(0, Some(&epoch)) {
            Replay::Events(ev) => {
                assert_eq!(ev.len(), 2);
                assert_eq!(ev[0].seq, approval_seq);
                assert_eq!(ev[1].data["streaming"], json!(false));
                assert_eq!(ev[1].data["data"]["text"], json!(text));
            }
            Replay::Resync { reason, .. } => panic!("unexpected resync: {reason}"),
        }
    }
}

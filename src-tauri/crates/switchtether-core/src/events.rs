//! Sequenced event bus with bounded replay.
//!
//! Every event gets a strictly increasing `seq` within an `epoch` (random per
//! process start). Reconnecting clients send their last seen `seq`/`epoch`; if
//! the gap is still in the ring buffer they receive the missed events, otherwise
//! a `resync` instruction tells them to refetch state over REST.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::broadcast;

pub const DEFAULT_CAPACITY: usize = 10_000;
/// Soft heap budget for retained ring frames (keeps at least `MIN_RETAINED` recent frames
/// even if individual frames are large, so idle tray memory stays bounded after heavy streams).
pub const DEFAULT_MAX_BYTES: usize = 8 * 1024 * 1024;
const MIN_RETAINED: usize = 16;
/// Coalescing window for `streaming: true` `session.event` frames (leading + trailing).
const STREAM_COALESCE_INTERVAL: Duration = Duration::from_millis(60);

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

struct Inner {
    next_seq: u64,
    ring: VecDeque<(Arc<EventFrame>, usize)>,
    ring_bytes: usize,
}

#[derive(Default)]
struct StreamCoalescer {
    last_sent: HashMap<(String, String), Instant>,
    /// Latest coalesced payload and earliest wall-clock time it may be flushed.
    pending: HashMap<(String, String), (Value, Instant)>,
    scheduled: bool,
}

pub struct EventBus {
    epoch: String,
    capacity: usize,
    max_bytes: usize,
    inner: Mutex<Inner>,
    coalescer: Mutex<StreamCoalescer>,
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
                ring: VecDeque::new(),
                ring_bytes: 0,
            }),
            coalescer: Mutex::new(StreamCoalescer::default()),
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
        self.publish_inner(topic.into(), data, None)
    }

    pub fn publish_to(&self, device_id: &str, topic: impl Into<String>, data: Value) -> u64 {
        self.publish_inner(topic.into(), data, Some(device_id.to_string()))
    }

    /// Publish a `session.event` frame, coalescing rapid `streaming: true` updates for the same
    /// `(session_id, event_id)` into ~60 ms leading+trailing bursts when running inside a Tokio
    /// runtime. Non-streaming frames flush any superseded pending frames for the same session and
    /// publish immediately so ordering and final text are preserved.
    pub fn publish_session_event(
        self: &Arc<Self>,
        session_id: &str,
        event_id: &str,
        streaming: bool,
        data: Value,
    ) {
        if !streaming {
            let mut stale = Vec::new();
            {
                let mut c = self.coalescer.lock();
                let key = (session_id.to_string(), event_id.to_string());
                c.pending.remove(&key);
                c.last_sent.remove(&key);
                // Flush any other in-flight streaming event of the same session before this
                // non-streaming event so causal ordering is kept.
                let other_keys: Vec<(String, String)> = c
                    .pending
                    .keys()
                    .filter(|(sid, _)| sid == session_id)
                    .cloned()
                    .collect();
                for k in other_keys {
                    if let Some((v, _)) = c.pending.remove(&k) {
                        stale.push(v);
                        c.last_sent.insert(k, Instant::now());
                    }
                }
            }
            for v in stale {
                self.publish("session.event", v);
            }
            self.publish("session.event", data);
            return;
        }

        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            // Synchronous tests without a Tokio runtime publish immediately.
            self.publish("session.event", data);
            return;
        };

        let now = Instant::now();
        let key = (session_id.to_string(), event_id.to_string());
        let (send_now, spawn_flusher) = {
            let mut c = self.coalescer.lock();
            if c.last_sent.len() > 256 {
                c.last_sent
                    .retain(|_, t| now.saturating_duration_since(*t) < Duration::from_secs(10));
            }
            let due = c
                .last_sent
                .get(&key)
                .map(|last| *last + STREAM_COALESCE_INTERVAL)
                .unwrap_or(now);
            if now >= due {
                c.pending.remove(&key);
                c.last_sent.insert(key, now);
                (true, false)
            } else {
                c.pending.insert(key, (data.clone(), due));
                let spawn = if !c.scheduled {
                    c.scheduled = true;
                    true
                } else {
                    false
                };
                (false, spawn)
            }
        };

        if send_now {
            self.publish("session.event", data);
        } else if spawn_flusher {
            let bus = self.clone();
            handle.spawn(async move {
                bus.run_stream_flusher().await;
            });
        }
    }

    async fn run_stream_flusher(self: Arc<Self>) {
        loop {
            let (ready, next_due) = {
                let mut c = self.coalescer.lock();
                let now = Instant::now();
                let mut ready = Vec::new();
                let mut next_due: Option<Instant> = None;
                let mut ready_keys = Vec::new();
                for (k, (_, due)) in &c.pending {
                    if *due <= now {
                        ready_keys.push(k.clone());
                    } else {
                        next_due = Some(match next_due {
                            Some(cur) => cur.min(*due),
                            None => *due,
                        });
                    }
                }
                for k in ready_keys {
                    if let Some((v, _)) = c.pending.remove(&k) {
                        c.last_sent.insert(k, now);
                        ready.push(v);
                    }
                }
                if ready.is_empty() && next_due.is_none() {
                    c.scheduled = false;
                    return;
                }
                (ready, next_due)
            };
            for v in ready {
                self.publish("session.event", v);
            }
            if let Some(due) = next_due {
                let wait = due.saturating_duration_since(Instant::now());
                if !wait.is_zero() {
                    tokio::time::sleep(wait).await;
                }
            } else {
                // Re-check once in case new items arrived while publishing.
                let mut c = self.coalescer.lock();
                if c.pending.is_empty() {
                    c.scheduled = false;
                    return;
                }
            }
        }
    }

    fn publish_inner(&self, topic: String, data: Value, device_id: Option<String>) -> u64 {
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
        inner.ring.push_back((frame.clone(), approx));
        inner.ring_bytes += approx;
        while inner.ring.len() > self.capacity
            || (inner.ring_bytes > self.max_bytes && inner.ring.len() > MIN_RETAINED)
        {
            if let Some((_, bytes)) = inner.ring.pop_front() {
                inner.ring_bytes = inner.ring_bytes.saturating_sub(bytes);
            }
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
        let oldest = inner.ring.front().map(|(f, _)| f.seq).unwrap_or(head + 1);
        if since + 1 < oldest {
            return Replay::Resync {
                head_seq: head,
                reason: "gap",
            };
        }
        let start = inner.ring.partition_point(|(f, _)| f.seq <= since);
        Replay::Events(
            inner
                .ring
                .iter()
                .skip(start)
                .map(|(f, _)| f.clone())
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
    async fn streaming_events_coalesce_and_flush_final() {
        let bus = EventBus::new(64);
        let mut rx = bus.subscribe();
        // Leading frame goes out immediately.
        bus.publish_session_event("s1", "e1", true, json!({ "n": 0, "streaming": true }));
        for n in 1..20 {
            bus.publish_session_event("s1", "e1", true, json!({ "n": n, "streaming": true }));
        }
        // Final non-streaming frame supersedes any coalesced intermediate frame immediately.
        bus.publish_session_event("s1", "e1", false, json!({ "n": 20, "streaming": false }));

        let first = rx.recv().await.unwrap();
        let second = rx.recv().await.unwrap();
        assert_eq!(first.data["n"], 0);
        assert_eq!(second.data["n"], 20);
        assert!(rx.try_recv().is_err());

        // Trailing flush delivers the latest streaming update after the coalesce window.
        bus.publish_session_event("s1", "e2", true, json!({ "n": 100 }));
        bus.publish_session_event("s1", "e2", true, json!({ "n": 101 }));
        bus.publish_session_event("s1", "e2", true, json!({ "n": 102 }));
        let lead = rx.recv().await.unwrap();
        assert_eq!(lead.data["n"], 100);
        let trail = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(trail.data["n"], 102);
    }
}

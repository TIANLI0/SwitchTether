//! Per-session event log: assigns per-session `seq`, supports in-place updates
//! by event id, keeps full payloads (bounded), and publishes changes to the
//! global event bus as `session.event`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::json;

use super::model::{AgentEvent, EventDraft};
use crate::events::EventBus;

/// Max bytes of out-of-band payload kept per session.
pub const PAYLOAD_BUDGET: usize = 32 * 1024 * 1024;

pub struct SessionLog {
    pub session_id: String,
    events: Vec<AgentEvent>,
    index: HashMap<String, usize>,
    payloads: HashMap<String, String>,
    payload_bytes: usize,
    seq_floor: u64,
    bus: Option<Arc<EventBus>>,
    attachments: Option<Arc<super::attachments::AttachmentStore>>,
    /// Messages sent from a phone, waiting for their `user_message` event:
    /// (normalized text, client id). The event gets `data.clientId` so the
    /// phone can replace its optimistic bubble exactly.
    expected: Vec<(String, String, std::time::Instant)>,
    /// Cached result of [`Self::nested_in_subagents`] for `page_main`, cleared when
    /// events that can affect sub-agent nesting are inserted or structurally updated.
    nested_cache: Mutex<Option<HashSet<String>>>,
}

fn normalize(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl SessionLog {
    pub fn new(session_id: impl Into<String>, bus: Option<Arc<EventBus>>) -> Self {
        Self {
            session_id: session_id.into(),
            events: Vec::new(),
            index: HashMap::new(),
            payloads: HashMap::new(),
            payload_bytes: 0,
            seq_floor: 0,
            bus,
            attachments: None,
            expected: Vec::new(),
            nested_cache: Mutex::new(None),
        }
    }

    pub(crate) fn with_attachments(
        mut self,
        store: Option<Arc<super::attachments::AttachmentStore>>,
    ) -> Self {
        self.attachments = store;
        self
    }

    /// The session became known under its own conversation id (Codex thread, dsh session):
    /// events carry the new id from now on, earlier ones are relabelled.
    pub fn rekey(&mut self, session_id: &str) {
        self.session_id = session_id.to_string();
        for e in &mut self.events {
            e.session_id = session_id.to_string();
        }
        *self.nested_cache.get_mut() = None;
    }

    /// Remember that `text` was just sent with `client_id` (the command id).
    pub fn expect_user_message(&mut self, text: &str, client_id: &str) {
        self.expected
            .retain(|(_, _, at)| at.elapsed() < std::time::Duration::from_secs(600));
        self.expected.push((
            normalize(text),
            client_id.to_string(),
            std::time::Instant::now(),
        ));
    }

    fn tag_client_id(&mut self, d: &mut EventDraft) {
        if d.kind != "user_message" || self.expected.is_empty() || d.data.get("clientId").is_some()
        {
            return;
        }
        let text = normalize(d.data.get("text").and_then(|t| t.as_str()).unwrap_or(""));
        if let Some(i) = self.expected.iter().position(|(t, _, _)| *t == text) {
            let (_, id, _) = self.expected.remove(i);
            d.data["clientId"] = json!(id);
        }
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    pub fn last_seq(&self) -> u64 {
        self.events.last().map(|e| e.seq).unwrap_or(0)
    }

    /// Insert a new event or replace the existing one with the same id
    /// (keeping its seq). Returns the stored event.
    pub fn upsert(&mut self, mut d: EventDraft, publish: bool) -> AgentEvent {
        if !self.index.contains_key(&d.id) {
            self.tag_client_id(&mut d);
        }
        if d.kind == "user_message" {
            split_attachment_block(&mut d, self.attachments.as_deref());
            super::delegation::split_user_message(&mut d);
        }
        if let Some(p) = d.payload.take() {
            self.store_payload(&d.id, p);
        }
        let mut invalidate_nested = false;
        let ev = if let Some(&i) = self.index.get(&d.id) {
            let existing = &mut self.events[i];
            if d.kind == "user_message" && d.data.get("clientId").is_none() {
                if let Some(client_id) = existing.data.get("clientId") {
                    d.data["clientId"] = client_id.clone();
                }
            }
            let new_parent = d.parent_id.or(existing.parent_id.take());
            if existing.kind != d.kind
                || existing.parent_id != new_parent
                || matches!(d.kind, "subagent" | "tool_call" | "tool_result")
            {
                invalidate_nested = true;
            }
            existing.ts = d.ts;
            existing.kind = d.kind.to_string();
            existing.turn_id = d.turn_id.or(existing.turn_id.take());
            existing.parent_id = new_parent;
            existing.streaming = d.streaming;
            existing.data = d.data;
            existing.clone()
        } else {
            invalidate_nested = true;
            let seq = self.last_seq().max(self.seq_floor) + 1;
            let ev = AgentEvent {
                id: d.id.clone(),
                seq,
                session_id: self.session_id.clone(),
                turn_id: d.turn_id,
                ts: d.ts,
                kind: d.kind.to_string(),
                parent_id: d.parent_id,
                streaming: d.streaming,
                data: d.data,
            };
            self.index.insert(d.id, self.events.len());
            self.events.push(ev.clone());
            ev
        };
        if invalidate_nested {
            *self.nested_cache.get_mut() = None;
        }
        if publish {
            if let Some(bus) = &self.bus {
                bus.publish_session_event(&ev.session_id, &ev.id, ev.streaming, json!(ev));
            }
        }
        ev
    }

    pub(super) fn remove_events(&mut self, ids: &HashSet<String>) {
        if ids.is_empty() {
            return;
        }
        self.seq_floor = self.seq_floor.max(self.last_seq());
        self.events.retain(|event| !ids.contains(&event.id));
        self.index = self
            .events
            .iter()
            .enumerate()
            .map(|(i, e)| (e.id.clone(), i))
            .collect();
        self.payloads.retain(|id, _| !ids.contains(id));
        self.payload_bytes = self.payloads.values().map(String::len).sum();
        *self.nested_cache.get_mut() = None;
        self.notify_history_changed();
    }

    pub(super) fn empty_snapshot(&self) -> Self {
        Self::new(self.session_id.clone(), None).with_attachments(self.attachments.clone())
    }

    pub(super) fn install_snapshot(&mut self, mut snapshot: Self) {
        snapshot.bus = self.bus.clone();
        snapshot.expected = std::mem::take(&mut self.expected);
        *self = snapshot;
        self.notify_history_changed();
    }

    pub(super) fn notify_history_changed(&self) {
        if let Some(bus) = &self.bus {
            bus.publish(
                "session.history_changed",
                json!({"sessionId":self.session_id}),
            );
        }
    }

    /// Mutate an existing event's data in place.
    pub fn update<F: FnOnce(&mut AgentEvent)>(
        &mut self,
        id: &str,
        publish: bool,
        f: F,
    ) -> Option<AgentEvent> {
        let i = *self.index.get(id)?;
        f(&mut self.events[i]);
        let ev = self.events[i].clone();
        if matches!(ev.kind.as_str(), "subagent" | "tool_call" | "tool_result") {
            *self.nested_cache.get_mut() = None;
        }
        if publish {
            if let Some(bus) = &self.bus {
                bus.publish_session_event(&ev.session_id, &ev.id, ev.streaming, json!(ev));
            }
        }
        Some(ev)
    }

    pub fn get(&self, id: &str) -> Option<&AgentEvent> {
        self.index.get(id).map(|&i| &self.events[i])
    }

    fn store_payload(&mut self, id: &str, text: String) {
        if self.payload_bytes + text.len() > PAYLOAD_BUDGET {
            return; // preview only; `truncated` stays true in the event
        }
        self.payload_bytes += text.len();
        if let Some(old) = self.payloads.insert(id.to_string(), text) {
            self.payload_bytes -= old.len();
        }
    }

    pub fn payload(&self, id: &str) -> Option<&str> {
        self.payloads.get(id).map(|s| s.as_str())
    }

    /// Page of events. `before`/`after` are exclusive seq bounds; default is
    /// the newest `limit` events. Returned oldest-first.
    pub fn page(
        &self,
        before: Option<u64>,
        after: Option<u64>,
        limit: usize,
    ) -> (Vec<AgentEvent>, bool) {
        let limit = limit.clamp(1, 500);
        if let Some(a) = after {
            let start = self.events.partition_point(|e| e.seq <= a);
            let end = (start + limit).min(self.events.len());
            return (self.events[start..end].to_vec(), end < self.events.len());
        }
        let end = match before {
            Some(b) => self.events.partition_point(|e| e.seq < b),
            None => self.events.len(),
        };
        let start = end.saturating_sub(limit);
        (self.events[start..end].to_vec(), start > 0)
    }

    /// [`Self::page`] of the main conversation (`scope=main`, docs/PROTOCOL.md §7.5): events that
    /// ran inside a sub-agent are skipped and `limit` counts only the events returned. Sub-agent
    /// rows, the calls that started them (and their results), and permission requests / questions
    /// raised inside a sub-agent (the user must answer them) stay.
    pub fn page_main(
        &self,
        before: Option<u64>,
        after: Option<u64>,
        limit: usize,
    ) -> (Vec<AgentEvent>, bool) {
        let limit = limit.clamp(1, 500);
        let mut cache = self.nested_cache.lock();
        let nested = cache.get_or_insert_with(|| {
            self.nested_in_subagents()
                .into_iter()
                .map(str::to_string)
                .collect()
        });
        let keep = |e: &&AgentEvent| !nested.contains(e.id.as_str());
        if let Some(a) = after {
            let start = self.events.partition_point(|e| e.seq <= a);
            let mut it = self.events[start..].iter().filter(keep);
            let page: Vec<AgentEvent> = it.by_ref().take(limit).cloned().collect();
            return (page, it.next().is_some());
        }
        let end = match before {
            Some(b) => self.events.partition_point(|e| e.seq < b),
            None => self.events.len(),
        };
        let mut it = self.events[..end].iter().rev().filter(keep);
        let mut page: Vec<AgentEvent> = it.by_ref().take(limit).cloned().collect();
        let more = it.next().is_some();
        page.reverse();
        (page, more)
    }

    /// Ids of the events that ran inside a sub-agent: their `parentId` chain reaches a
    /// `subagent` row, the call it hangs under, or a call that starts sub-agents (Claude
    /// `Agent` / `Task`, Codex `spawn_agent`, OpenCode `task`, DeepSeek Harness `subagent*`).
    fn nested_in_subagents(&self) -> HashSet<&str> {
        let mut roots: HashSet<&str> = HashSet::new();
        let mut by_call: HashMap<&str, &AgentEvent> = HashMap::new();
        for e in &self.events {
            let call = e.data.get("callId").and_then(|v| v.as_str());
            match e.kind.as_str() {
                "subagent" => {
                    roots.insert(e.id.as_str());
                    roots.extend(e.parent_id.as_deref());
                    roots.extend(call);
                }
                "tool_call" => {
                    if let Some(c) = call {
                        by_call.insert(c, e);
                    }
                    let name = e.data.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    if matches!(name, "Agent" | "Task" | "spawn_agent" | "task")
                        || name.starts_with("subagent")
                    {
                        roots.insert(e.id.as_str());
                        roots.extend(call);
                    }
                }
                _ => {}
            }
        }
        if roots.is_empty() {
            return HashSet::new();
        }
        let mut nested = HashSet::new();
        for e in &self.events {
            if matches!(
                e.kind.as_str(),
                "subagent" | "approval_request" | "question"
            ) {
                continue;
            }
            // A spawn call's own result belongs to the conversation.
            if e.kind == "tool_result" {
                if let Some(c) = e.data.get("callId").and_then(|v| v.as_str()) {
                    if roots.contains(c) && by_call.get(c).is_some_and(|tc| tc.parent_id.is_none())
                    {
                        continue;
                    }
                }
            }
            let mut parent = e.parent_id.as_deref();
            let mut hops = 0;
            while let Some(p) = parent {
                if roots.contains(p) {
                    nested.insert(e.id.as_str());
                    break;
                }
                hops += 1;
                if hops > 64 {
                    break;
                }
                parent = self
                    .index
                    .get(p)
                    .map(|&i| &self.events[i])
                    .or_else(|| by_call.get(p).copied())
                    .and_then(|pe| pe.parent_id.as_deref());
            }
        }
        nested
    }

    pub fn iter(&self) -> impl Iterator<Item = &AgentEvent> {
        self.events.iter()
    }

    /// Insert a new event at its place in time: before the first event with a later `ts`
    /// (instants, any offset), or last. Only for a log that was just built and that no client has
    /// read yet (the `seq` of every later event moves up by one); nothing is published.
    pub fn insert_by_ts(&mut self, d: EventDraft) {
        if self.index.contains_key(&d.id) {
            self.upsert(d, false);
            return;
        }
        let at = |ts: &str| chrono::DateTime::parse_from_rfc3339(ts).ok();
        let pos = at(&d.ts)
            .and_then(|t| {
                self.events
                    .iter()
                    .position(|e| at(&e.ts).is_some_and(|et| et > t))
            })
            .unwrap_or(self.events.len());
        let ev = AgentEvent {
            id: d.id,
            seq: 0,
            session_id: self.session_id.clone(),
            turn_id: d.turn_id,
            ts: d.ts,
            kind: d.kind.to_string(),
            parent_id: d.parent_id,
            streaming: d.streaming,
            data: d.data,
        };
        self.events.insert(pos, ev);
        for i in pos..self.events.len() {
            self.events[i].seq = if i == 0 {
                1
            } else {
                self.events[i - 1].seq + 1
            };
            self.index.insert(self.events[i].id.clone(), i);
        }
        *self.nested_cache.get_mut() = None;
    }
}

/// A message sent with phone attachments carries a block of paths (see `attachments::compose`);
/// the timeline shows the user's own text and the files as `data.attachments` instead.
pub(crate) fn split_attachment_block(
    d: &mut EventDraft,
    store: Option<&super::attachments::AttachmentStore>,
) {
    let Some(text) = d.data.get("text").and_then(|t| t.as_str()) else {
        return;
    };
    if let Some((user, mut files)) = super::attachments::split(text) {
        if let (Some(store), Some(images)) = (store, d.data["imageItems"].as_array()) {
            store.omit_inline_image_echoes(&mut files, images);
        }
        d.data["text"] = json!(user);
        d.data["attachments"] = json!(files);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn d(id: &str, kind: &'static str) -> EventDraft {
        EventDraft::new(id, kind, "t", json!({ "id": id }))
    }

    #[test]
    fn upsert_keeps_seq() {
        let mut log = SessionLog::new("s", None);
        log.upsert(d("a", "user_message"), false);
        log.upsert(d("b", "tool_call"), false);
        let mut b2 = d("b", "tool_call");
        b2.data = json!({ "status": "completed" });
        let ev = log.upsert(b2, false);
        assert_eq!(ev.seq, 2);
        assert_eq!(log.len(), 2);
        assert_eq!(log.get("b").unwrap().data["status"], "completed");
    }

    #[test]
    fn phone_upload_echo_keeps_one_inline_preview_and_other_attachments() {
        use base64::Engine;

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(super::super::attachments::AttachmentStore::new(
            dir.path().join("attachments"),
        ));
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
        let upload = |name: &str, bytes: &[u8]| {
            let id = store
                .begin("phone", "s", name, bytes.len() as u64, None)
                .unwrap()
                .attachment_id;
            store.chunk("phone", "s", &id, 0, bytes).unwrap();
            id
        };
        let other_png = [png.as_slice(), b"different"].concat();
        let ids = vec![
            upload("photo.png", png),
            upload("other.png", &other_png),
            upload("notes.txt", b"notes"),
        ];
        let files = store.resolve("phone", "s", &ids).unwrap();
        let text = super::super::attachments::compose("Look here", &files);
        let data_url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(png)
        );
        let images = json!([{ "kind": "url", "url": data_url }]);
        let mut log = SessionLog::new("s", None).with_attachments(Some(store));
        let event = log.upsert(
            EventDraft::new(
                "message",
                "user_message",
                "t",
                json!({ "text": text, "images": 1, "imageItems": images }),
            ),
            false,
        );
        assert_eq!(event.data["text"], "Look here");
        assert_eq!(event.data["imageItems"], images);
        let names: Vec<_> = event.data["attachments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|file| file["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["other.png", "notes.txt"]);
    }

    #[test]
    fn paging() {
        let mut log = SessionLog::new("s", None);
        for i in 0..10 {
            log.upsert(d(&format!("e{i}"), "system"), false);
        }
        let (p, more) = log.page(None, None, 3);
        assert_eq!(p.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![8, 9, 10]);
        assert!(more);
        let (p, more) = log.page(Some(8), None, 3);
        assert_eq!(p.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![5, 6, 7]);
        assert!(more);
        let (p, more) = log.page(None, Some(8), 10);
        assert_eq!(p.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![9, 10]);
        assert!(!more);
        let (p, more) = log.page(Some(2), None, 10);
        assert_eq!(p.len(), 1);
        assert!(!more);
    }

    #[test]
    fn publishes_to_bus() {
        let bus = EventBus::new(16);
        let mut log = SessionLog::new("s", Some(bus.clone()));
        log.upsert(d("a", "user_message"), true);
        assert_eq!(bus.head_seq(), 1);
    }

    fn child(
        id: &str,
        kind: &'static str,
        parent: Option<&str>,
        data: serde_json::Value,
    ) -> EventDraft {
        let mut e = EventDraft::new(id, kind, "t", data);
        e.parent_id = parent.map(String::from);
        e
    }

    #[test]
    fn main_scope_skips_what_ran_inside_sub_agents() {
        let mut log = SessionLog::new("s", None);
        log.upsert(d("u1", "user_message"), false);
        log.upsert(
            child(
                "m1:0",
                "tool_call",
                None,
                json!({"callId":"toolu_a","name":"Agent"}),
            ),
            false,
        );
        // A sub-agent's own steps, before its row exists (stream-json).
        log.upsert(
            child(
                "m2:0",
                "tool_call",
                Some("toolu_a"),
                json!({"callId":"toolu_g","name":"Grep"}),
            ),
            false,
        );
        log.upsert(
            child(
                "res:toolu_g",
                "tool_result",
                Some("toolu_a"),
                json!({"callId":"toolu_g"}),
            ),
            false,
        );
        log.upsert(
            child(
                "sa:toolu_a",
                "subagent",
                Some("toolu_a"),
                json!({"callId":"toolu_a","agentId":"x"}),
            ),
            false,
        );
        log.upsert(
            child("m3:0", "approval_request", Some("toolu_a"), json!({})),
            false,
        );
        // Nested deeper: a step under a step of the sub-agent.
        log.upsert(
            child("m4:0", "assistant_message", Some("m2:0"), json!({})),
            false,
        );
        log.upsert(
            child(
                "res:toolu_a",
                "tool_result",
                None,
                json!({"callId":"toolu_a"}),
            ),
            false,
        );
        log.upsert(d("m5:0", "assistant_message"), false);

        let (all, _) = log.page_main(None, None, 100);
        let ids: Vec<&str> = all.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["u1", "m1:0", "sa:toolu_a", "m3:0", "res:toolu_a", "m5:0"]
        );

        // `limit` counts returned events; older kept ones make `hasMore`.
        let (newest, more) = log.page_main(None, None, 2);
        assert_eq!(
            newest.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            vec!["res:toolu_a", "m5:0"]
        );
        assert!(more);
        let (older, more) = log.page_main(Some(newest[0].seq), None, 3);
        assert_eq!(
            older.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            vec!["m1:0", "sa:toolu_a", "m3:0"]
        );
        assert!(more);
        let (after, more) = log.page_main(None, Some(2), 2);
        assert_eq!(
            after.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            vec!["sa:toolu_a", "m3:0"]
        );
        assert!(more);
        // Without sub-agents the page is the plain one.
        let mut plain = SessionLog::new("p", None);
        for i in 0..5 {
            plain.upsert(d(&format!("e{i}"), "system"), false);
        }
        assert_eq!(plain.page_main(None, None, 3), plain.page(None, None, 3));
    }
}

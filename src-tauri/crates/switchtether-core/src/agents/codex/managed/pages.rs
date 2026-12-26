//! Passive recovery from the pages Desktop itself reads. A completion can be
//! only a summary. Never issue a resume or replay historical turn transitions.
use super::super::desktop::Voice;
use super::*;
use std::sync::Weak;

pub(super) struct Read {
    session: Weak<ManagedCodex>,
    child: Option<String>,
    page: Page,
}

enum Page {
    Turns(bool),
    Items(bool),
    Timeline,
    Realtime,
    Image {
        turn: String,
        item: String,
        index: usize,
    },
}

impl CodexConn {
    pub(super) fn track_read(&self, v: &Value) {
        let Some(id) = rpc_id_key(&v["id"]) else {
            return;
        };
        self.pages.lock().remove(&id);
        let p = &v["params"];
        let page = match v["method"].as_str() {
            Some("thread/turns/list") => Page::Turns(p["sortDirection"] != "asc"),
            Some("thread/items/list") => Page::Items(p["sortDirection"] == "desc"),
            Some("thread/items/read") => Page::Items(false),
            Some("thread/timeline/list") => Page::Timeline,
            Some("thread/realtime/list") => Page::Realtime,
            Some("thread/images/read") => {
                let (Some(turn), Some(item), Some(index)) =
                    (s(p, "turnId"), s(p, "itemId"), p["index"].as_u64())
                else {
                    return;
                };
                if index >= 128 {
                    return;
                }
                Page::Image {
                    turn,
                    item,
                    index: index as usize,
                }
            }
            _ => return,
        };
        let Some((thread, child)) = self.thread_of(v) else {
            return;
        };
        let mut pages = self.pages.lock();
        if pages.len() < 256 {
            pages.insert(
                id,
                Read {
                    session: Arc::downgrade(&thread),
                    child,
                    page,
                },
            );
        }
    }

    pub(super) fn replay_read(&self, id: &Value, result: &Value) {
        let Some(id) = rpc_id_key(id) else { return };
        let Some(read) = self.pages.lock().remove(&id) else {
            return;
        };
        let Some(thread) = read
            .session
            .upgrade()
            .filter(|t| t.liveness() == Liveness::Live)
        else {
            return;
        };
        let child = read.child.as_deref();
        match read.page {
            Page::Image { turn, item, index } => {
                thread.restore_image(&turn, &item, index, child, result)
            }
            Page::Turns(reverse) => thread.replay_turns(&result["data"], child, reverse),
            Page::Timeline | Page::Realtime | Page::Items(_) => {
                let Some(rows) = result["data"].as_array() else {
                    return;
                };
                let mut rows: Vec<_> = rows.iter().collect();
                if matches!(read.page, Page::Items(true)) {
                    rows.reverse();
                }
                if matches!(read.page, Page::Timeline | Page::Realtime) {
                    rows.sort_by_key(|r| r["position"].as_u64());
                }
                let mut voice = Voice::default();
                for row in rows {
                    if row["type"] == "realtime" || matches!(read.page, Page::Realtime) {
                        if let Some(mut draft) =
                            voice.item(&row["item"], true, &item_time(&row["item"]))
                        {
                            if let Some(tid) = child {
                                draft.id = scope_child_id(&draft.id, tid);
                                draft.parent_id = Some(format!("cx-sa-{tid}"));
                            }
                            if matches!(read.page, Page::Timeline) {
                                draft.data["timelinePosition"] = json!(row["position"].as_u64());
                            }
                            if thread.log.lock().get(&draft.id).is_none() {
                                thread.publish_draft(draft);
                            }
                        }
                    } else if let Some(turn) = row["turnId"].as_str() {
                        if row["outputDeferred"] != true {
                            thread.restore_item(
                                turn,
                                &row["item"],
                                child,
                                row["position"].as_u64(),
                            );
                        }
                    }
                }
            }
        }
    }
}

fn item_time(item: &Value) -> String {
    ["startedAtMs", "observedAtMs", "completedAtMs"]
        .iter()
        .find_map(|key| item[*key].as_i64())
        .map(crate::util::ms_to_rfc3339)
        .unwrap_or_else(crate::util::now_rfc3339)
}

impl ManagedCodex {
    pub(super) fn replay_turns(&self, data: &Value, child: Option<&str>, reverse: bool) {
        let Some(turns) = data.as_array() else { return };
        for index in 0..turns.len() {
            let turn = &turns[if reverse {
                turns.len() - 1 - index
            } else {
                index
            }];
            if turn["status"] == "inProgress" {
                continue;
            }
            let Some(id) = turn["id"].as_str() else {
                continue;
            };
            for item in turn["items"].as_array().into_iter().flatten() {
                self.restore_item(id, item, child, None);
            }
        }
    }

    fn restore_item(&self, turn: &str, item: &Value, child: Option<&str>, position: Option<u64>) {
        let Some(id) = item["id"].as_str().filter(|v| !v.is_empty()) else {
            return;
        };
        if turn.is_empty()
            || self.state.lock().turn_id.as_deref() == Some(turn)
            || matches!(
                item["status"].as_str(),
                Some("inProgress" | "running" | "pending")
            )
        {
            return;
        }
        let scoped = |id: String| match child {
            Some(tid) => scope_child_id(&id, tid),
            None => id,
        };
        let key = scoped(format!("cx-item-{id}"));
        {
            let mut log = self.log.lock();
            let hidden = item["type"] == "agentMessage" && super::super::desktop::hidden(item);
            let alias = match item["type"].as_str() {
                Some("agentMessage") => Some(scoped(format!("cx-a-{id}"))),
                Some("reasoning") => Some(scoped(format!("cx-r-{id}"))),
                _ => None,
            };
            let key = alias
                .filter(|other| {
                    log.get(other)
                        .is_some_and(|e| e.turn_id.as_deref() == Some(turn))
                })
                .unwrap_or(key);
            if let Some(existing) = log.get(&key) {
                if hidden && existing.turn_id.as_deref() == Some(turn) {
                    log.update(&key, true, |e| {
                        e.streaming = false;
                        e.data = super::super::desktop::hidden_data();
                        if let Some(pos) = position {
                            e.data["timelinePosition"] = json!(pos);
                        }
                    });
                    return;
                }
                if let Some(pos) = position.filter(|_| {
                    existing.turn_id.as_deref() == Some(turn)
                        && existing.data["timelinePosition"].is_null()
                }) {
                    log.update(&key, true, |e| e.data["timelinePosition"] = json!(pos));
                }
                return;
            }
        }
        // Never let an old snapshot change an active child's state or turn.
        if !matches!(
            item["type"].as_str(),
            Some(
                "userMessage"
                    | "agentMessage"
                    | "plan"
                    | "reasoning"
                    | "commandExecution"
                    | "fileChange"
                    | "webSearch"
                    | "mcpToolCall"
                    | "dynamicToolCall"
                    | "collabAgentToolCall"
                    | "subAgentActivity"
                    | "imageGeneration"
                    | "imageView"
                    | "functionCallOutput"
                    | "sleep"
                    | "hookPrompt"
                    | "contextCompaction"
                    | "enteredReviewMode"
                    | "exitedReviewMode"
            )
        ) {
            return;
        }
        for mut d in self.item_events(item, Some(turn), true, child) {
            d.ts = item_time(item);
            if let Some(tid) = child {
                d.id = scoped(d.id);
                d.parent_id = Some(
                    d.parent_id
                        .map(scoped)
                        .unwrap_or_else(|| format!("cx-sa-{tid}")),
                );
                if let Some(call_id) = d.data["callId"].as_str() {
                    d.data["callId"] = json!(scope_child_id(call_id, tid));
                }
            }
            super::super::redact_event(&mut d);
            let mut log = self.log.lock();
            if let Some(existing) = log.get(&d.id) {
                // Within the same snapshot a child can finish after its spawn.
                // Preserve the spawn position and never reopen a live or settled row.
                if d.kind == "subagent"
                    && existing.data["status"] == "running"
                    && matches!(
                        d.data["status"].as_str(),
                        Some("completed" | "interrupted" | "failed")
                    )
                    && existing.data["timelinePosition"]
                        .as_u64()
                        .zip(position)
                        .is_some_and(|(start, end)| end > start)
                {
                    let status = d.data["status"].clone();
                    log.update(&d.id, true, |e| e.data["status"] = status);
                }
                continue;
            }
            // Local rollouts also contain user/assistant echoes with synthesized IDs.
            if matches!(d.kind, "user_message" | "assistant_message" | "reasoning") {
                let echo = log
                    .iter()
                    .find(|e| {
                        e.kind == d.kind
                            && e.turn_id == d.turn_id
                            && e.parent_id == d.parent_id
                            && !e.id.starts_with("cx-item-")
                            && e.data["text"] == d.data["text"]
                            && e.data["phase"] == d.data["phase"]
                            && e.data["voice"] != true
                    })
                    .map(|e| e.id.clone());
                if let Some(id) = echo {
                    if let Some(pos) = position {
                        log.update(&id, true, |e| e.data["timelinePosition"] = json!(pos));
                    }
                    continue;
                }
            }
            if let Some(pos) = position {
                d.data["timelinePosition"] = json!(pos);
            }
            log.upsert(d, true);
        }
    }

    fn restore_image(
        &self,
        turn: &str,
        item: &str,
        index: usize,
        child: Option<&str>,
        result: &Value,
    ) {
        let mut key = format!("cx-item-{item}");
        if let Some(tid) = child {
            key = scope_child_id(&key, tid);
        }
        let (kind, image) = if let Some(url) = result["url"].as_str() {
            let (_, mut images, _) =
                super::super::user_content(&json!([{"type":"image","url":url}]));
            ("user_message", images.pop())
        } else if result["result"].is_string() && index == 0 {
            (
                "assistant_message",
                super::super::generated_image_data(result)["imageItems"][0]
                    .as_object()
                    .cloned()
                    .map(Value::Object),
            )
        } else {
            return;
        };
        let Some(image) = image else { return };
        let mut log = self.log.lock();
        let Some(e) = log.get(&key) else { return };
        if e.turn_id.as_deref() != Some(turn) || e.kind != kind || e.streaming {
            return;
        }
        let Some(images) = e.data["imageItems"].as_array() else {
            return;
        };
        if kind == "user_message" && index as u64 >= e.data["images"].as_u64().unwrap_or(0) {
            return;
        }
        if images.get(index) == Some(&image) {
            return;
        }
        let mut images = images.clone();
        if index >= images.len() {
            images.resize(index + 1, Value::Null);
        }
        images[index] = image;
        if images
            .iter()
            .map(|x| {
                x["data"]
                    .as_str()
                    .or_else(|| x["url"].as_str())
                    .map_or(0, str::len)
            })
            .sum::<usize>()
            <= 4 * 1024 * 1024
        {
            log.update(&key, true, |e| e.data["imageItems"] = Value::Array(images));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::codex::rollout::CodexParser;

    /// Reduced from a two-turn local mock-provider session recorded through
    /// the shim. Desktop 0.180.0-alpha.5.1 and 0.180.0 yielded identical
    /// projections after normalizing ids and stripping environment metadata.
    #[tokio::test]
    async fn recorded_queue_replays_identically_from_live_rollout_and_summary_pages() {
        let trace: Vec<Value> =
            include_str!("../../../../tests/fixtures/codex/desktop_queue.jsonl")
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
        for source in ["live", "rollout", "pages"] {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            let conn = CodexConn::new(tx, "desktop_app", PathBuf::from("."));
            let log = Arc::new(Mutex::new(SessionLog::new("codex:demo", None)));
            let th = ManagedCodex::attached(
                "codex:demo".into(),
                conn.clone(),
                "demo".into(),
                PathBuf::from("."),
                log.clone(),
            );
            conn.threads.lock().insert("demo".into(), th);
            let mut parser = CodexParser::new();
            for row in trace.iter().filter(|r| r["source"] == source) {
                if source == "live" {
                    conn.on_frame(json!({"t":"out","line":row["frame"].to_string()}))
                        .await;
                } else {
                    for d in parser.feed(&row["frame"]) {
                        log.lock().upsert(d, false);
                    }
                }
            }
            for _ in 0..2 {
                for row in trace.iter().filter(|r| r["source"] == "page") {
                    let req = json!({"method":row["frame"]["method"],"params":{"threadId":"demo"},"id":"page"});
                    let reply = json!({"id":"page","result":{"data":row["frame"]["data"]}});
                    conn.on_frame(json!({"t":"in","line":req.to_string()}))
                        .await;
                    conn.on_frame(json!({"t":"out","line":reply.to_string()}))
                        .await;
                }
            }
            let log = log.lock();
            let mut messages: Vec<_> = log
                .iter()
                .filter(|e| matches!(e.kind.as_str(), "user_message" | "assistant_message"))
                .collect();
            messages.sort_by_key(|e| e.data["timelinePosition"].as_u64());
            assert!(
                messages
                    .iter()
                    .all(|e| !e.streaming && e.data["timelinePosition"].is_u64()),
                "{source}"
            );
            assert_eq!(
                messages
                    .iter()
                    .map(|e| e.data["text"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                [
                    "local protocol probe",
                    "local commentary",
                    "local final_answer",
                    "queued local test",
                    "local commentary",
                    "local final_answer"
                ],
                "{source}"
            );
        }
    }
}

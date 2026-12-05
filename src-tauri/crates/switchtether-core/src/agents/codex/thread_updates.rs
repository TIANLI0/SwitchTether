//! Thread-scoped app-server state. Notifications that only carry a thread id must be hydrated.
use super::*;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(super) struct Updates {
    pending: HashMap<(String, bool), (u64, u64)>,
    voices: HashMap<String, Voice>,
}

#[derive(Default)]
struct Voice {
    // Servers may send both transcript families. Pick one per speaker per realtime session.
    version: Option<String>,
    audio_ms: u64,
    audio_seen: bool,
    negotiated: bool,
    keyed: HashMap<String, bool>,
    flat: HashMap<String, String>,
    last_flat: HashMap<String, (String, String, std::time::Instant)>,
    aliases: HashMap<String, String>,
    overlap: HashMap<String, String>,
}

fn scoped(id: &str, child: Option<&str>) -> String {
    child.map_or_else(|| id.to_owned(), |tid| scope_child_id(id, tid))
}

fn text_field(v: &Value, key: &str) -> Option<String> {
    v[key]
        .as_str()
        .map(|s| crate::redact::redact_text(&super::super::preview(s, 4096).0))
}

/// Resolve the nearest owning subagent, including nested calls and child agents' own spawn rows.
fn owns_turn(
    log: &SessionLog,
    event: &crate::agents::model::AgentEvent,
    child: Option<&str>,
) -> bool {
    if event.data["subtype"] == "goal" {
        return false;
    }
    let mut parent = event.parent_id.as_deref();
    for _ in 0..64 {
        let Some(id) = parent else { break };
        if let Some(owner) = id.strip_prefix("cx-sa-") {
            return child == Some(owner);
        }
        parent = log.get(id).and_then(|e| e.parent_id.as_deref());
    }
    child.is_none()
}

impl ManagedCodex {
    pub(super) fn record_state(
        &self,
        id: &str,
        data: Value,
        turn: Option<String>,
        child: Option<&str>,
    ) {
        let id = scoped(id, child);
        let mut log = self.log.lock();
        if log
            .get(&id)
            .is_some_and(|e| e.data == data && e.turn_id == turn)
        {
            return;
        }
        let mut d = EventDraft::new(id, "system", crate::util::now_rfc3339(), data);
        d.turn_id = turn;
        d.parent_id = child.map(|tid| format!("cx-sa-{tid}"));
        log.upsert(d, true);
    }

    pub(super) fn thread_update(
        self: &Arc<Self>,
        method: &str,
        p: &Value,
        child: Option<&str>,
    ) -> bool {
        let thread = p["threadId"].as_str().or(child).unwrap_or_default();
        match method {
            "thread/queue/changed" | "thread/reverted" => {
                if !thread.is_empty() {
                    self.schedule_snapshot(thread, method == "thread/reverted", child.is_some());
                }
                true
            }
            "thread/realtime/started" | "thread/realtime/closed" => {
                let active = method.ends_with("/started");
                let mut updates = self.updates.lock();
                let previous = updates.voices.remove(thread).unwrap_or_default();
                let version = if active {
                    text_field(p, "version")
                } else {
                    previous.version
                };
                if active {
                    updates.voices.insert(
                        thread.to_owned(),
                        Voice {
                            version: version.clone(),
                            ..Voice::default()
                        },
                    );
                }
                self.record_state(
                    "cx-realtime",
                    json!({
                        "subtype": "realtime_state",
                        "active": active,
                        "version": version,
                        "reason": text_field(p, "reason"),
                        "audioMs": if active { 0 } else { previous.audio_ms },
                        "audioOutput": !active && previous.audio_seen,
                        "negotiated": !active && previous.negotiated,
                        "text": if active { "Voice session started" } else { "Voice session ended" }
                    }),
                    None,
                    child,
                );
                false
            }
            "thread/realtime/outputAudio/delta" | "thread/realtime/sdp" => {
                let mut updates = self.updates.lock();
                let voice = updates.voices.entry(thread.to_owned()).or_default();
                if method.ends_with("/sdp") {
                    voice.negotiated = true;
                } else {
                    let chunk = &p["audio"];
                    if let Some(rate) = chunk["sampleRate"].as_u64().filter(|r| *r > 0) {
                        let ms = chunk["samplesPerChannel"]
                            .as_u64()
                            .unwrap_or_default()
                            .saturating_mul(1000)
                            / rate;
                        voice.audio_ms = voice.audio_ms.saturating_add(ms);
                    }
                    if voice.audio_seen {
                        return true;
                    }
                    voice.audio_seen = true;
                }
                let id = scoped("cx-realtime", child);
                let mut log = self.log.lock();
                log.update(&id, true, |e| {
                    e.data["audioOutput"] = json!(voice.audio_seen);
                    e.data["negotiated"] = json!(voice.negotiated);
                });
                true
            }
            "thread/realtime/itemAdded" => {
                let item = &p["item"];
                if matches!(item["type"].as_str(), Some("frame" | "transcriptSegment"))
                    && item["id"].is_string()
                {
                    self.thread_update("thread/realtime/item/completed", p, child);
                }
                true
            }
            "mcpServer/startupStatus/updated" | "mcpServer/oauthLogin/completed"
                if !thread.is_empty() =>
            {
                let name = text_field(p, "name").unwrap_or_default();
                let mut report = HostActivity::default();
                report.observe(method, p);
                self.record_state(&format!("cx-mcp-{}-{name}",if method.contains("oauth") {"login"}else{"startup"}),json!({"subtype":"host_activity","entries":report.snapshot(),"text":"MCP server status"}),None,child);
                true
            }
            "thread/realtime/transcript/delta" | "thread/realtime/transcript/done" => {
                let Some(role @ ("user" | "assistant")) = p["role"].as_str() else {
                    return true;
                };
                let done = method.ends_with("/done");
                let Some(value) = p[if done { "text" } else { "delta" }].as_str() else {
                    return true;
                };
                let mut updates = self.updates.lock();
                let voice = updates.voices.entry(thread.to_owned()).or_default();
                if *voice.keyed.entry(role.into()).or_insert(false) {
                    return true;
                }
                let id = voice
                    .flat
                    .entry(role.into())
                    .or_insert_with(|| {
                        scoped(&format!("cx-voice-flat-{}", crate::util::new_id()), child)
                    })
                    .clone();
                if done {
                    voice.flat.remove(role);
                    voice.last_flat.insert(
                        role.to_owned(),
                        (
                            id.clone(),
                            crate::redact::redact_text(value),
                            std::time::Instant::now(),
                        ),
                    );
                }
                let mut log = self.log.lock();
                let text = if done {
                    value.to_owned()
                } else {
                    let previous = log
                        .get(&id)
                        .and_then(|e| e.data["text"].as_str())
                        .unwrap_or_default();
                    format!("{previous}{value}")
                };
                let mut draft = EventDraft::new(
                    id,
                    "system",
                    crate::util::now_rfc3339(),
                    json!({"subtype":"voice_transcript","role":role,"text":crate::redact::redact_text(&text)}),
                );
                draft.streaming = !done;
                draft.parent_id = child.map(|tid| format!("cx-sa-{tid}"));
                log.upsert(draft, true);
                true
            }
            "thread/realtime/item/started" | "thread/realtime/item/completed" => {
                let done = method.ends_with("/completed");
                let Some(mut d) = super::super::activity::voice_transcript(
                    &p["item"],
                    &crate::util::now_rfc3339(),
                    done,
                ) else {
                    return true;
                };
                let role = d.data["role"].as_str().unwrap_or_default();
                let mut updates = self.updates.lock();
                let voice = updates.voices.entry(thread.to_owned()).or_default();
                let was_keyed = voice.keyed.insert(role.to_owned(), true) == Some(true);
                let native = d.id.clone();
                if !was_keyed {
                    let open = voice.flat.remove(role);
                    let finished = voice
                        .last_flat
                        .remove(role)
                        .filter(|(_, text, when)| {
                            when.elapsed() < Duration::from_secs(1)
                                && d.data["text"] == text.as_str()
                        })
                        .map(|(id, _, _)| id);
                    if let Some(id) = open.or(finished) {
                        voice.aliases.insert(native.clone(), id);
                    }
                }
                d.id = voice
                    .aliases
                    .get(&native)
                    .cloned()
                    .unwrap_or_else(|| scoped(&native, child));
                let mut log = self.log.lock();
                if d.data["text"] == "" {
                    if let Some(prev) = log.get(&d.id) {
                        d.data["text"] = prev.data["text"].clone();
                    }
                }
                if !was_keyed
                    && !done
                    && native != d.id
                    && !d.data["text"].as_str().unwrap_or("").is_empty()
                {
                    voice
                        .overlap
                        .insert(native.clone(), d.data["text"].as_str().unwrap_or("").into());
                }
                if done {
                    voice.overlap.remove(&native);
                }
                d.parent_id = child.map(|tid| format!("cx-sa-{tid}"));
                log.upsert(d, true);
                true
            }
            "thread/realtime/item/transcript/delta" => {
                let (Some(id), Some(delta)) = (p["itemId"].as_str(), p["delta"].as_str()) else {
                    return true;
                };
                let native = format!("cx-voice-{id}");
                let mut updates = self.updates.lock();
                let voice = updates.voices.entry(thread.to_owned()).or_default();
                let key = voice
                    .aliases
                    .get(&native)
                    .cloned()
                    .unwrap_or_else(|| scoped(&native, child));
                let mut delta = delta;
                if let Some(prefix) = voice.overlap.remove(&native) {
                    if let Some(rest) = delta.strip_prefix(&prefix) {
                        delta = rest;
                    } else if let Some(rest) = prefix.strip_prefix(delta) {
                        voice.overlap.insert(native, rest.to_owned());
                        return true;
                    }
                }
                let mut log = self.log.lock();
                if log.get(&key).is_some_and(|e| e.streaming) {
                    log.update(&key, true, |e| {
                        let text =
                            format!("{}{delta}", e.data["text"].as_str().unwrap_or_default());
                        e.data["text"] = json!(crate::redact::redact_text(&text));
                    });
                }
                true
            }
            "thread/compacted" => {
                let Some(turn) = s(p, "turnId") else {
                    return true;
                };
                self.record_state(
                    &format!("cx-compact-{turn}"),
                    json!({"subtype":"compacted","text":"Conversation compacted"}),
                    Some(turn),
                    child,
                );
                true
            }
            "turn/moderationMetadata" => {
                if let Some(turn) = s(p, "turnId") {
                    self.record_state(
                        &format!("cx-moderation-{turn}"),
                        json!({"subtype":"moderation","text":"Moderation metadata received"}),
                        Some(turn),
                        child,
                    );
                }
                true
            }
            "thread/prediction/updated" => {
                let Some(turn) = s(p, "sourceTurnId") else {
                    return true;
                };
                let text = text_field(&p["result"], "text").unwrap_or_default();
                self.record_state(
                    &format!("cx-prediction-{turn}"),
                    json!({"subtype":"prediction","text":text}),
                    Some(turn),
                    child,
                );
                true
            }
            "model/safetyBuffering/updated" | "model/verification" => {
                let Some(turn) = s(p, "turnId") else {
                    return true;
                };
                let (kind, data) = if method == "model/verification" {
                    (
                        "model_verification",
                        json!({"subtype":"model_verification","verified":p["verifications"].as_array().is_some_and(|v|v.iter().any(|v|v=="trustedAccessForCyber")),"text":"Model verification updated"}),
                    )
                } else {
                    (
                        "model_buffering",
                        json!({"subtype":"model_buffering","visible":p["showBufferingUi"]==true,"model":text_field(p,"model"),"text":"Model response buffering"}),
                    )
                };
                self.record_state(&format!("cx-{kind}-{turn}"), data, Some(turn), child);
                true
            }
            "thread/environment/connected"
            | "thread/environment/disconnected"
            | "thread/attachment/updated"
            | "thread/project/updated"
            | "thread/section/changed"
            | "thread/readState/changed"
            | "thread/archived"
            | "thread/unarchived"
            | "thread/deleted"
            | "thread/closed" => {
                let (kind, id, value) = match method {
                    "thread/attachment/updated" => (
                        "attachment",
                        text_field(p, "attachmentId"),
                        json!({"operation":p["operation"].as_str().filter(|op| matches!(*op, "created" | "deleted")),"type":text_field(p,"attachmentType")}),
                    ),
                    "thread/environment/connected" | "thread/environment/disconnected" => (
                        "environment",
                        text_field(p, "environmentId"),
                        json!({"connected":method.ends_with("/connected")}),
                    ),
                    "thread/closed" => ("closed", None, json!({})),
                    "thread/project/updated" => {
                        ("project", None, json!({"id":text_field(p,"projectId")}))
                    }
                    "thread/section/changed" => {
                        ("section", None, json!({"id":text_field(p,"sectionId")}))
                    }
                    "thread/readState/changed" => (
                        "read_state",
                        None,
                        json!({"unread":!p["readState"]["firstUnread"].is_null()}),
                    ),
                    _ => (
                        "archive",
                        None,
                        json!({"state":method.trim_start_matches("thread/")}),
                    ),
                };
                self.record_state(&format!("cx-workspace-{kind}-{}",id.as_deref().unwrap_or("")),json!({"subtype":"thread_state","field":kind,"target":id,"value":value,"text":method}),None,child);
                true
            }
            _ => false,
        }
    }

    pub(crate) fn refresh_desktop_queue(self: &Arc<Self>, thread: &str) {
        self.schedule_snapshot(thread, false, false);
    }

    fn schedule_snapshot(self: &Arc<Self>, thread: &str, revert: bool, child: bool) {
        let key = (thread.to_owned(), revert);
        let mut updates = self.updates.lock();
        let cutoff = if revert {
            self.log.lock().last_seq()
        } else {
            0
        };
        if let Some((version, seq)) = updates.pending.get_mut(&key) {
            *version += 1;
            *seq = cutoff;
            return;
        }
        updates.pending.insert(key.clone(), (1, cutoff));
        let me = self.clone();
        tokio::spawn(async move {
            loop {
                let (version, cutoff) = me.updates.lock().pending[&key];
                let child = child.then_some(key.0.as_str());
                // Only remove rows already present before this read. New turns can stream while awaiting it.
                let candidates: Vec<_> = if revert {
                    let log = me.log.lock();
                    log.iter()
                        .filter(|e| e.seq <= cutoff && owns_turn(&log, e, child))
                        .filter_map(|e| e.turn_id.clone().map(|t| (e.id.clone(), t)))
                        .collect()
                } else {
                    Vec::new()
                };
                let mut result = me.read_snapshot(&key.0, revert).await;
                if result.as_ref().is_err_and(|e| {
                    matches!(
                        e.code,
                        crate::error::ErrorCode::Internal
                            | crate::error::ErrorCode::BackendUnavailable
                    )
                }) {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    result = me.read_snapshot(&key.0, revert).await;
                }
                let mut updates = me.updates.lock();
                if updates.pending.get(&key) != Some(&(version, cutoff)) {
                    continue;
                }
                updates.pending.remove(&key);
                match result {
                    Ok((rows, _)) if revert => {
                        let turns: HashSet<&str> = rows.iter().filter_map(Value::as_str).collect();
                        let mut remove: HashSet<String> = candidates
                            .into_iter()
                            .filter(|(_, t)| !turns.contains(t.as_str()))
                            .map(|(id, _)| id)
                            .collect();
                        let mut log = me.log.lock();
                        let stale_warning = scoped("cx-revert-refresh", child);
                        if log.get(&stale_warning).is_some() {
                            remove.insert(stale_warning);
                        }
                        loop {
                            let before = remove.len();
                            for e in log.iter() {
                                if e.parent_id.as_ref().is_some_and(|p| remove.contains(p)) {
                                    remove.insert(e.id.clone());
                                }
                            }
                            if before == remove.len() {
                                break;
                            }
                        }
                        if remove.is_empty() {
                            log.notify_history_changed();
                        } else {
                            log.remove_events(&remove);
                        }
                        drop(log);
                        let removed_pending = {
                            let mut pending = me.pending.lock();
                            let before = pending.len();
                            pending.retain(|_, p| !remove.contains(&p.event_id));
                            pending.len() < before
                        };
                        if removed_pending {
                            me.after_request_resolved();
                        }
                    }
                    Ok((rows, more)) => {
                        if !rows.is_empty()
                            || me
                                .log
                                .lock()
                                .get(&scoped("cx-desktop-queue", child))
                                .is_some()
                        {
                            me.record_state("cx-desktop-queue",json!({"subtype":"desktop_queue","entries":rows,"hasMore":more,"text":"Desktop message queue"}),None,child);
                        }
                    }
                    Err(e) => {
                        log::debug!("Codex snapshot unavailable: {}", e.message);
                        if revert {
                            me.record_state("cx-revert-refresh", json!({
                                "subtype": "revert_refresh_failed",
                                "text": "Codex reverted this thread, but its retained history could not be read."
                            }), None, child);
                        }
                    }
                }
                break;
            }
        });
    }

    async fn read_snapshot(&self, thread: &str, revert: bool) -> ApiResult<(Vec<Value>, bool)> {
        let mut result = Vec::new();
        let mut cursor = None;
        let mut cursors = HashSet::new();
        loop {
            let mut params = json!({"threadId":thread,"limit":if revert {100} else {30}});
            if revert {
                params["itemsView"] = json!("notLoaded");
            }
            if let Some(c) = &cursor {
                params["cursor"] = json!(c);
            }
            let page = self
                .request(
                    if revert {
                        "thread/turns/list"
                    } else {
                        "thread/queue/list"
                    },
                    params,
                    Duration::from_secs(12),
                )
                .await?;
            let Some(rows) = page["data"].as_array() else {
                return Err(ApiError::conflict("Codex returned an invalid page"));
            };
            if revert {
                for r in rows {
                    let Some(id) = r["id"].as_str() else {
                        return Err(ApiError::conflict("Codex returned a turn without an id"));
                    };
                    result.push(json!(id));
                }
            } else {
                result.extend(
                    rows.iter()
                        .filter_map(|q| super::super::activity::queue_entry(&q["input"])),
                );
            }
            let Some(next) = page["nextCursor"].as_str() else {
                return Ok((result, false));
            };
            if !revert {
                return Ok((result, true));
            }
            if !cursors.insert(next.to_owned()) {
                return Err(ApiError::conflict("Codex repeated a history cursor"));
            }
            cursor = Some(next.to_owned());
        }
    }
}

/// Process-wide, bounded diagnostics for the explicit /status command. Never retain raw stdout,
/// file paths, result snippets, auth URLs, login identifiers, MCP payloads or credentials.
#[derive(Default)]
pub(super) struct HostActivity(std::collections::BTreeMap<&'static str, Value>);

impl HostActivity {
    pub(super) fn observe(&mut self, method: &str, p: &Value) {
        let count = |key: &str| p[key].as_array().map(Vec::len);
        let (key, data) = match method {
            "account/updated" => (
                "account",
                json!({"plan":text_field(p,"planType"),"authMode":text_field(p,"authMode")}),
            ),
            "account/login/completed" => ("login", json!({"success":p["success"].as_bool()})),
            "account/gatewayOAuth/changed" => ("gateway", json!({"state":text_field(p,"status")})),
            "account/rateLimits/updated" => (
                "rateLimits",
                json!({"primaryUsedPercent":p.pointer("/rateLimits/primary/usedPercent").and_then(Value::as_f64),"secondaryUsedPercent":p.pointer("/rateLimits/secondary/usedPercent").and_then(Value::as_f64),"resetsAt":p.pointer("/rateLimits/primary/resetsAt").and_then(Value::as_i64)}),
            ),
            "mcpServer/startupStatus/updated" => (
                "mcpStartup",
                json!({"name":text_field(p,"name"),"state":text_field(p,"status")}),
            ),
            "mcpServer/oauthLogin/completed" => (
                "mcpLogin",
                json!({"name":text_field(p,"name"),"success":p["success"].as_bool()}),
            ),
            "mcpServer/event/stream/notification" => ("mcpEvent", json!({})),
            "remoteControl/status/changed" => {
                ("remoteControl", json!({"state":text_field(p,"status")}))
            }
            "fs/changed" => ("filesChanged", json!({"count":count("changedPaths")})),
            "app/list/updated" => ("appsChanged", json!({"count":count("data")})),
            "skills/changed" => ("skillsChanged", json!({})),
            "externalAgentConfig/import/progress" | "externalAgentConfig/import/completed" => (
                "configImport",
                json!({"completed":method.ends_with("/completed"),"count":count("itemTypeResults")}),
            ),
            "thread/search/partial" => ("threadSearch", json!({"count":count("data")})),
            "fuzzyFileSearch/sessionUpdated" | "fuzzyFileSearch/sessionCompleted" => (
                "fileSearch",
                json!({"completed":method.ends_with("Completed"),"count":count("files")}),
            ),
            "command/exec/outputDelta" | "process/outputDelta" => ("processOutput", json!({})),
            "process/exited" => ("processExit", json!({"exitCode":p["exitCode"].as_i64()})),
            "windows/worldWritableWarning" => (
                "windowsPermissions",
                json!({"count":(count("samplePaths").unwrap_or(0) as u64).saturating_add(p["extraCount"].as_u64().unwrap_or(0))}),
            ),
            "windowsSandbox/setupCompleted" => (
                "windowsSandbox",
                json!({"mode":text_field(p,"mode"),"success":p["success"].as_bool()}),
            ),
            "project/changed" => (
                "projectsChanged",
                json!({"change":text_field(p,"changeType")}),
            ),
            _ => return,
        };
        self.0.insert(key, data);
    }

    pub(super) fn snapshot(&self) -> Vec<Value> {
        self.0
            .iter()
            .map(|(kind, data)| json!({"kind":kind,"details":data}))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn attached() -> (
        Arc<ManagedCodex>,
        Arc<CodexConn>,
        tokio::sync::mpsc::UnboundedReceiver<String>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let conn = CodexConn::new(tx, "desktop_app", PathBuf::from("."));
        let th = ManagedCodex::attached(
            "codex:fixture".into(),
            conn.clone(),
            "fixture".into(),
            PathBuf::from("."),
            Arc::new(Mutex::new(SessionLog::new("codex:fixture", None))),
        );
        conn.threads.lock().insert("fixture".into(), th.clone());
        (th, conn, rx)
    }
    async fn next(rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>) -> Value {
        let frame: Value = serde_json::from_str(
            &tokio::time::timeout(Duration::from_secs(3), rx.recv())
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        serde_json::from_str(frame["line"].as_str().unwrap()).unwrap()
    }
    async fn answer(conn: &CodexConn, req: &Value, result: Value) {
        conn.on_frame(
            json!({"t":"out","line":json!({"id":req["id"],"result":result}).to_string()}),
        )
        .await;
        tokio::task::yield_now().await;
    }
    #[tokio::test]
    async fn snapshots_coalesce_and_revert_preserves_live_turns() {
        let (th, conn, mut rx) = attached();
        let f: Value = serde_json::from_str(include_str!(
            "../../../../../../protocol/fixtures/codex_thread_updates.json"
        ))
        .unwrap();
        let notify = |method: &str, mut p: Value| {
            p["threadId"] = json!("fixture");
            th.on_notification(method, p);
        };
        notify("thread/queue/changed", json!({}));
        let stale = next(&mut rx).await;
        assert_eq!(stale["method"], "thread/queue/list");
        notify("thread/queue/changed", json!({}));
        answer(&conn, &stale, json!({"data":[],"nextCursor":null})).await;
        let fresh = next(&mut rx).await;
        answer(&conn,&fresh,json!({"data":[{"input":[{"type":"text","text":"Check notes"},{"type":"localImage","path":"sensitive-path"}],"responsesapiClientMetadata":{"secret":"never"}}]})).await;
        notify(
            "thread/prediction/updated",
            json!({"sourceTurnId":"t1","result":{"type":"completed","text":"Run the checks"}}),
        );
        notify(
            "thread/environment/connected",
            json!({"environmentId":"dev"}),
        );
        notify(
            "model/safetyBuffering/updated",
            json!({"turnId":"t1","showBufferingUi":true,"model":"gpt"}),
        );
        for row in f["events"].as_array().unwrap() {
            assert_eq!(
                th.log.lock().get(row["id"].as_str().unwrap()).unwrap().data,
                row["data"]
            );
        }
        for (id, turn) in [("a", "t1"), ("b", "t2")] {
            notify(
                "item/completed",
                json!({"turnId":turn,"item":{"id":id,"type":"agentMessage","text":id}}),
            );
        }
        notify("thread/reverted", json!({}));
        let page = next(&mut rx).await;
        notify(
            "item/completed",
            json!({"turnId":"new","item":{"id":"new","type":"agentMessage","text":"late"}}),
        );
        answer(&conn, &page, json!({"data":[],"nextCursor":"continuation"})).await;
        let nextpage = next(&mut rx).await;
        assert_eq!(nextpage["params"]["cursor"], "continuation");
        answer(
            &conn,
            &nextpage,
            json!({"data":[{"id":"t1"}],"nextCursor":null}),
        )
        .await;
        let log = th.log.lock();
        assert!(log.get("cx-item-a").is_some());
        assert!(log.get("cx-item-b").is_none());
        assert!(log.get("cx-item-new").is_some());
    }
    #[test]
    fn raw_tool_output_and_structured_completion_share_one_row_in_either_order() {
        let (th, _, _) = attached();
        let post = |item| {
            th.on_notification(
                "item/completed",
                json!({"threadId":"fixture","turnId":"t","item":item}),
            )
        };
        let raw = json!({"type":"functionCallOutput","id":"tool","name":"test","output":[{"type":"input_text","text":"output"},{"type":"input_image","image_url":"private-image"}]});
        post(raw.clone());
        let first = th.log.lock().get("cx-item-tool").unwrap().clone();
        assert_eq!(first.data["images"], 1);
        assert!(!first.data.to_string().contains("private-image"));
        post(
            json!({"type":"commandExecution","id":"tool","command":"test","status":"completed","aggregatedOutput":"output"}),
        );
        post(raw);
        let log = th.log.lock();
        let tool = log.get("cx-item-tool").unwrap();
        assert_eq!(tool.seq, first.seq);
        assert_eq!(tool.kind, "tool_call");
        assert!(!log.iter().any(|e| e.data["subtype"] == "raw_output"));
    }

    #[test]
    fn desktop_metadata_does_not_open_unrelated_archived_threads() {
        let (_, conn, _) = attached();
        for method in [
            "thread/archived",
            "thread/queue/changed",
            "thread/readState/changed",
            "thread/reverted",
        ] {
            let notification = json!({"method":method,"params":{"threadId":"other"}});
            assert!(conn
                .discover(&json!({"t":"out","line":notification.to_string()}))
                .is_empty());
        }
    }

    #[test]
    fn mixed_transcripts_and_host_diagnostics_keep_private_fields_out() {
        let (th, _, _) = attached();
        let post = |method: &str, mut p: Value| {
            p["threadId"] = json!("fixture");
            th.on_notification(method, p);
        };
        post(
            "thread/realtime/transcript/delta",
            json!({"role":"user","delta":"Hel"}),
        );
        post(
            "thread/realtime/item/started",
            json!({"item":{"type":"transcriptSegment","id":"v","role":"user","text":""}}),
        );
        post(
            "thread/realtime/item/transcript/delta",
            json!({"itemId":"v","delta":"Hel"}),
        );
        post(
            "thread/realtime/item/transcript/delta",
            json!({"itemId":"v","delta":"lo"}),
        );
        assert_eq!(th.log.lock().iter().next().unwrap().data["text"], "Hello");
        post(
            "thread/realtime/item/completed",
            json!({"item":{"type":"transcriptSegment","id":"v","role":"user","text":"Hello"}}),
        );
        post(
            "thread/realtime/transcript/done",
            json!({"role":"user","text":"Hello"}),
        );
        assert_eq!(th.log.lock().len(), 1);
        let mut host = HostActivity::default();
        host.observe(
            "account/gatewayOAuth/changed",
            &json!({"status":"pending","authUrl":"private-login-url","error":"private-error"}),
        );
        host.observe("process/outputDelta", &json!({"delta":"private-output"}));
        let report = json!(host.snapshot()).to_string();
        assert!(report.contains("pending"));
        assert!(!report.contains("private"));
    }
}

//! OpenCode messages and parts → SwitchTether events.
//!
//! OpenCode keeps a conversation as messages (`user` / `assistant`, one assistant message per
//! model step) made of parts (`text`, `reasoning`, `tool`, `file`, `step-start`, `step-finish`,
//! `compaction`, `retry`, …). The same JSON is stored in its database (`message.data`,
//! `part.data`, without the ids) and sent by `opencode serve` as `message.updated` /
//! `message.part.updated` / `message.part.delta` events, so one mapper serves history, the live
//! view of a session started on the computer and sessions SwitchTether runs. Event ids are
//! derived from OpenCode's own ids, so a part seen again (history then live, or a re-read row)
//! updates its event in place.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use crate::agents::model::{self, EventDraft};
use crate::agents::store::SessionLog;

const TEXT_LIMIT: usize = 64 * 1024;
const REASONING_LIMIT: usize = 32 * 1024;
const RESULT_LIMIT: usize = 8 * 1024;
const DIFF_LIMIT: usize = 256 * 1024;

fn clip(text: &str, max: usize) -> (String, bool) {
    model::preview(text, max)
}

fn ts_of(ms: Option<i64>) -> String {
    ms.filter(|m| *m > 0)
        .map(crate::util::ms_to_rfc3339)
        .unwrap_or_else(crate::util::now_rfc3339)
}

fn s<'a>(v: &'a Value, ptr: &str) -> Option<&'a str> {
    v.pointer(ptr).and_then(Value::as_str)
}

fn n(v: &Value, ptr: &str) -> u64 {
    v.pointer(ptr)
        .and_then(|x| x.as_u64().or_else(|| x.as_f64().map(|f| f.max(0.0) as u64)))
        .unwrap_or(0)
}

/// Category of an OpenCode tool (built-in names; MCP tools are `<server>_<tool>`).
pub fn category(tool: &str) -> &'static str {
    match tool {
        "bash" | "shell" => "shell",
        "edit" | "multiedit" | "apply_patch" | "patch" => "edit",
        "write" => "write",
        "read" => "read",
        "glob" | "grep" | "list" | "ls" | "codesearch" | "lsp" => "search",
        "webfetch" | "websearch" => "web",
        "task" => "task",
        "todowrite" | "todoread" => "todo",
        "question" => "question",
        "plan_exit" | "plan_enter" => "plan",
        _ => "other",
    }
}

/// `pending | running | completed | error` → the protocol's tool status.
fn tool_status(state: &Value) -> &'static str {
    match s(state, "/status") {
        Some("pending") => "pending",
        Some("running") => "running",
        Some("completed") => "completed",
        Some("error") => {
            let e = s(state, "/error").unwrap_or_default().to_ascii_lowercase();
            if e.contains("abort") || e.contains("interrupt") || e.contains("cancel") {
                "interrupted"
            } else if e.contains("rejected") || e.contains("denied") {
                "denied"
            } else {
                "failed"
            }
        }
        _ => "pending",
    }
}

/// Path shown for a file the agent worked on: relative to the session's folder when inside it.
fn rel_path(path: &str, cwd: Option<&str>) -> String {
    let norm = |p: &str| p.replace('\\', "/");
    let p = norm(path);
    if let Some(c) = cwd.map(norm).filter(|c| !c.is_empty()) {
        let c = c.trim_end_matches('/').to_string();
        let (pl, cl) = if cfg!(windows) {
            (p.to_lowercase(), c.to_lowercase())
        } else {
            (p.clone(), c.clone())
        };
        if let Some(rest) = pl.strip_prefix(&format!("{cl}/")) {
            return p[p.len() - rest.len()..].to_string();
        }
    }
    p
}

/// Input in the shape the phone knows from Claude Code (`file_path`, `old_string`, …) next to
/// OpenCode's own keys; secrets redacted.
fn normalized_input(tool: &str, input: &Value) -> Value {
    let mut v = input.clone();
    crate::redact::redact_json(&mut v);
    if let Some(o) = v.as_object_mut() {
        let alias = |o: &mut serde_json::Map<String, Value>, from: &str, to: &str| {
            if let Some(x) = o.get(from).cloned() {
                o.entry(to.to_string()).or_insert(x);
            }
        };
        alias(o, "filePath", "file_path");
        alias(o, "oldString", "old_string");
        alias(o, "newString", "new_string");
        alias(o, "replaceAll", "replace_all");
        if tool == "task" {
            alias(o, "subagentType", "subagent_type");
        }
    }
    v
}

fn tool_title(tool: &str, input: &Value, state_title: Option<&str>, cwd: Option<&str>) -> String {
    let file = input
        .get("filePath")
        .or_else(|| input.get("path"))
        .and_then(Value::as_str)
        .map(|p| rel_path(p, cwd));
    let t = match tool {
        "bash" => input
            .get("description")
            .and_then(Value::as_str)
            .or_else(|| input.get("command").and_then(Value::as_str))
            .map(str::to_string),
        "read" | "write" | "edit" | "multiedit" => file,
        "glob" | "grep" => input
            .get("pattern")
            .and_then(Value::as_str)
            .map(str::to_string),
        "webfetch" => input.get("url").and_then(Value::as_str).map(str::to_string),
        "websearch" | "codesearch" => input
            .get("query")
            .and_then(Value::as_str)
            .map(str::to_string),
        "task" => input
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string),
        "todowrite" => Some("Update plan".into()),
        "question" => Some("Ask a question".into()),
        "skill" => input
            .get("name")
            .and_then(Value::as_str)
            .map(|n| format!("Skill {n}")),
        _ => None,
    }
    .or_else(|| state_title.filter(|t| !t.is_empty()).map(str::to_string))
    .unwrap_or_else(|| tool.to_string());
    let t = t.lines().next().unwrap_or_default().to_string();
    crate::redact::redact_text(&clip(&t, 300).0)
}

/// `<task_result>…</task_result>` of a finished `task` call, else the whole output.
fn task_result(output: &str) -> String {
    let inner = output
        .split_once("<task_result>")
        .and_then(|(_, r)| r.split_once("</task_result>").map(|(x, _)| x))
        .unwrap_or(output);
    inner.trim().to_string()
}

#[derive(Default, Clone)]
struct MessageInfo {
    role: String,
    /// Turn = the user message an assistant message answers (`parentID`), or the user message.
    turn: String,
    model: Option<String>,
    agent: Option<String>,
    completed: bool,
    created_ms: Option<i64>,
    /// The summary a compaction wrote (not an answer).
    summary: bool,
}

/// Maps OpenCode records of one session (and, for sessions SwitchTether runs, its live events).
#[derive(Default)]
pub struct OcMapper {
    /// Folder of the session (paths are shown relative to it).
    cwd: Option<String>,
    messages: HashMap<String, MessageInfo>,
    /// User message id → its visible text parts (part id, text), in order.
    user_texts: HashMap<String, Vec<(String, String)>>,
    /// A full part can be replayed from history or republished on the event stream.
    user_images: HashMap<String, HashSet<String>>,
    /// Text / reasoning part id → (kind, message id, text so far), for deltas.
    texts: HashMap<String, (&'static str, String, String)>,
    /// Tool call id → (part id, message id, last status).
    tools: HashMap<String, (String, String, &'static str)>,
    /// Turn → assistant message id → token usage of that message.
    usage: HashMap<String, HashMap<String, Value>>,
    /// Texts of messages the phone sent that have not appeared yet (oldest first).
    pending_phone: Vec<String>,
    /// Child sessions (sub-agents) by their session id → spawning call id.
    pub subagents: HashMap<String, String>,
    /// User messages that are not what the user typed (a command's expanded prompt).
    hidden_users: std::collections::HashSet<String>,
    /// The next new user message is a command's expanded prompt.
    hide_next_user: u32,
    /// Last context use seen (input + cache tokens of the newest step).
    pub last_context_tokens: u64,
}

impl OcMapper {
    pub fn new(cwd: Option<String>) -> Self {
        Self {
            cwd,
            ..Default::default()
        }
    }

    /// The phone just sent `text`: the user message that shows up next with it is the phone's.
    pub fn expect_phone_message(&mut self, text: &str) {
        let t = text.split_whitespace().collect::<Vec<_>>().join(" ");
        self.pending_phone.push(t);
        if self.pending_phone.len() > 16 {
            self.pending_phone.remove(0);
        }
    }

    /// The next user message OpenCode creates is the expanded prompt of a command the phone ran
    /// (shown as the typed `/name args` instead).
    pub fn hide_next_user_message(&mut self) {
        self.hide_next_user += 1;
    }

    /// Model of the newest assistant message (`provider/model`), if any.
    pub fn last_model(&self) -> Option<String> {
        self.messages
            .iter()
            .filter(|(_, m)| m.role == "assistant")
            .max_by(|a, b| a.0.cmp(b.0))
            .and_then(|(_, m)| m.model.clone())
    }

    /// Agent (`build`, `plan`, …) of the newest message.
    pub fn last_agent(&self) -> Option<String> {
        self.messages
            .iter()
            .max_by(|a, b| a.0.cmp(b.0))
            .and_then(|(_, m)| m.agent.clone())
    }

    /// Whether the newest assistant message is still being written.
    pub fn open_turn(&self) -> bool {
        self.messages
            .iter()
            .max_by(|a, b| a.0.cmp(b.0))
            .is_some_and(|(_, m)| m.role == "assistant" && !m.completed)
    }

    /// One message (`message.updated` `info`, or a `message` row with its id).
    pub fn message(&mut self, info: &Value, log: &mut SessionLog, publish: bool) {
        let Some(id) = info.get("id").and_then(Value::as_str).map(str::to_string) else {
            return;
        };
        let role = s(info, "/role").unwrap_or("assistant").to_string();
        let turn = if role == "user" {
            id.clone()
        } else {
            s(info, "/parentID").unwrap_or(&id).to_string()
        };
        let model = match (
            s(info, "/providerID").or_else(|| s(info, "/model/providerID")),
            s(info, "/modelID").or_else(|| s(info, "/model/modelID")),
        ) {
            (Some(p), Some(m)) => Some(format!("{p}/{m}")),
            (None, Some(m)) => Some(m.to_string()),
            _ => None,
        };
        let completed = info
            .pointer("/time/completed")
            .is_some_and(|v| !v.is_null());
        let created_ms = info.pointer("/time/created").and_then(Value::as_i64);
        let was_completed = self.messages.get(&id).is_some_and(|m| m.completed);
        if role == "user" && !self.messages.contains_key(&id) && self.hide_next_user > 0 {
            self.hide_next_user -= 1;
            self.hidden_users.insert(id.clone());
        }
        self.messages.insert(
            id.clone(),
            MessageInfo {
                role: role.clone(),
                turn: turn.clone(),
                model,
                agent: s(info, "/agent")
                    .or_else(|| s(info, "/mode"))
                    .map(String::from),
                completed,
                created_ms,
                summary: info.get("summary").and_then(Value::as_bool) == Some(true),
            },
        );
        if role == "user" {
            return;
        }
        if let Some(t) = info.get("tokens").filter(|t| t.is_object()) {
            let input = n(t, "/input");
            let read = n(t, "/cache/read");
            let write = n(t, "/cache/write");
            if input + read + write > 0 {
                self.last_context_tokens = input + read + write + n(t, "/output");
            }
            self.usage
                .entry(turn.clone())
                .or_default()
                .insert(id.clone(), json!({ "tokens": t, "cost": info.get("cost") }));
        }
        if !completed || was_completed {
            return;
        }
        let ts = ts_of(info.pointer("/time/completed").and_then(Value::as_i64));
        // Tool calls of a step that ended without finishing them were cut off.
        let aborted = s(info, "/error/name") == Some("MessageAbortedError");
        let open: Vec<(String, String)> = self
            .tools
            .iter()
            .filter(|(_, (_, msg, st))| *msg == id && matches!(*st, "pending" | "running"))
            .map(|(call, (part, _, _))| (call.clone(), part.clone()))
            .collect();
        for (call, _) in &open {
            let st = if aborted { "interrupted" } else { "failed" };
            log.update(&format!("tc:{call}"), publish, |e| {
                e.data["status"] = json!(st);
            });
            if let Some(t) = self.tools.get_mut(call) {
                t.2 = st;
            }
        }
        if let Some(err) = info.get("error").filter(|e| e.is_object()) {
            let mut d = if aborted {
                EventDraft::new(
                    format!("int:{id}"),
                    "status",
                    ts.clone(),
                    json!({ "state": "interrupted", "detail": "Interrupted" }),
                )
            } else {
                let msg = s(err, "/data/message")
                    .or_else(|| s(err, "/message"))
                    .or_else(|| s(err, "/name"))
                    .unwrap_or("Error");
                EventDraft::new(
                    format!("err:{id}"),
                    "error",
                    ts.clone(),
                    json!({ "message": crate::redact::redact_text(&clip(msg, 2000).0) }),
                )
            };
            d.turn_id = Some(turn.clone());
            log.upsert(d, publish);
        }
        self.emit_usage(&turn, &ts, log, publish);
    }

    /// Token use of a turn: the sum over its steps (one usage row per turn).
    fn emit_usage(&self, turn: &str, ts: &str, log: &mut SessionLog, publish: bool) {
        let Some(steps) = self.usage.get(turn) else {
            return;
        };
        let (mut i, mut o, mut r, mut w, mut cost) = (0u64, 0u64, 0u64, 0u64, 0f64);
        for v in steps.values() {
            let t = &v["tokens"];
            i += n(t, "/input");
            o += n(t, "/output") + n(t, "/reasoning");
            r += n(t, "/cache/read");
            w += n(t, "/cache/write");
            cost += v.get("cost").and_then(Value::as_f64).unwrap_or(0.0);
        }
        if i + o + r + w == 0 {
            return;
        }
        let mut data = json!({
            "inputTokens": i, "outputTokens": o, "cacheReadTokens": r, "cacheWriteTokens": w,
        });
        if cost > 0.0 {
            data["costUsd"] = json!(cost);
        }
        let mut d = EventDraft::new(format!("usage:{turn}"), "usage", ts.to_string(), data);
        d.turn_id = Some(turn.to_string());
        log.upsert(d, publish);
    }

    fn turn_of(&self, msg: &str) -> String {
        self.messages
            .get(msg)
            .map(|m| m.turn.clone())
            .unwrap_or_else(|| msg.to_string())
    }

    fn is_user(&self, msg: &str) -> bool {
        self.messages.get(msg).is_some_and(|m| m.role == "user")
    }

    fn user_message(&mut self, msg: &str, log: &mut SessionLog, publish: bool) {
        if self.hidden_users.contains(msg) {
            return;
        }
        let text = self
            .user_texts
            .get(msg)
            .map(|v| {
                v.iter()
                    .map(|(_, t)| t.as_str())
                    .collect::<Vec<_>>()
                    .join("\n\n")
            })
            .unwrap_or_default();
        let images = self.user_images.get(msg).map_or(0, HashSet::len);
        if text.trim().is_empty() && images == 0 {
            return;
        }
        let id = format!("ocu:{msg}");
        let existing_source = log
            .get(&id)
            .and_then(|e| e.data.get("source").and_then(Value::as_str))
            .map(String::from);
        let source = existing_source.unwrap_or_else(|| {
            let norm = text.split_whitespace().collect::<Vec<_>>().join(" ");
            match self.pending_phone.iter().position(|p| *p == norm) {
                Some(i) => {
                    self.pending_phone.remove(i);
                    "phone".into()
                }
                None => "unknown".into(),
            }
        });
        let mut data = json!({ "text": text, "source": source });
        if images > 0 {
            data["images"] = json!(images);
        }
        if let Some(c) = log.get(&id).and_then(|e| e.data.get("clientId").cloned()) {
            data["clientId"] = c;
        }
        let created = self.messages.get(msg).and_then(|m| m.created_ms);
        let mut d = EventDraft::new(id, "user_message", ts_of(created), data);
        d.turn_id = Some(msg.to_string());
        log.upsert(d, publish);
    }

    /// One part (`message.part.updated` `part`, or a `part` row with its ids).
    pub fn part(&mut self, part: &Value, log: &mut SessionLog, publish: bool) {
        let (Some(pid), Some(msg)) = (s(part, "/id"), s(part, "/messageID")) else {
            return;
        };
        let (pid, msg) = (pid.to_string(), msg.to_string());
        let turn = self.turn_of(&msg);
        let user = self.is_user(&msg);
        match s(part, "/type").unwrap_or_default() {
            "text" => {
                let synthetic = part.get("synthetic").and_then(Value::as_bool) == Some(true)
                    || part.get("ignored").and_then(Value::as_bool) == Some(true);
                let text = s(part, "/text").unwrap_or_default().to_string();
                if user {
                    if synthetic {
                        return;
                    }
                    let parts = self.user_texts.entry(msg.clone()).or_default();
                    match parts.iter_mut().find(|(p, _)| *p == pid) {
                        Some(x) => x.1 = text,
                        None => parts.push((pid, text)),
                    }
                    self.user_message(&msg, log, publish);
                    return;
                }
                if synthetic && text.trim().is_empty() {
                    return;
                }
                let done = part.pointer("/time/end").is_some_and(|v| !v.is_null());
                self.texts.insert(
                    pid.clone(),
                    ("assistant_message", msg.clone(), text.clone()),
                );
                self.emit_text("assistant_message", &pid, &msg, &text, !done, log, publish);
            }
            "reasoning" => {
                let text = s(part, "/text").unwrap_or_default().to_string();
                let done = part.pointer("/time/end").is_some_and(|v| !v.is_null());
                self.texts
                    .insert(pid.clone(), ("reasoning", msg.clone(), text.clone()));
                self.emit_text("reasoning", &pid, &msg, &text, !done, log, publish);
            }
            "file" if user && s(part, "/mime").is_some_and(|m| m.starts_with("image/")) => {
                if !self.user_images.entry(msg.clone()).or_default().insert(pid) {
                    return;
                }
                self.user_message(&msg, log, publish);
            }
            "tool" => self.tool(part, &pid, &msg, &turn, log, publish),
            "compaction" => {
                let auto = part.get("auto").and_then(Value::as_bool) == Some(true);
                let mut d = EventDraft::new(
                    format!("ocp:{pid}"),
                    "system",
                    ts_of(self.messages.get(&msg).and_then(|m| m.created_ms)),
                    json!({
                        "subtype": "compaction",
                        "text": if auto { "Conversation compacted automatically" } else { "Conversation compacted" },
                    }),
                );
                d.turn_id = Some(turn);
                log.upsert(d, publish);
            }
            "retry" => {
                let msg_text = s(part, "/error/data/message")
                    .or_else(|| s(part, "/error/message"))
                    .unwrap_or("The request failed");
                let mut d = EventDraft::new(
                    format!("ocp:{pid}"),
                    "system",
                    ts_of(part.pointer("/time/created").and_then(Value::as_i64)),
                    json!({
                        "subtype": "retry",
                        "text": format!(
                            "Retrying (attempt {}): {}",
                            n(part, "/attempt"),
                            crate::redact::redact_text(&clip(msg_text, 500).0)
                        ),
                    }),
                );
                d.turn_id = Some(turn);
                log.upsert(d, publish);
            }
            "subtask" => {
                let desc = s(part, "/description").unwrap_or("Sub-task");
                let mut d = EventDraft::new(
                    format!("ocp:{pid}"),
                    "system",
                    crate::util::now_rfc3339(),
                    json!({
                        "subtype": "subtask",
                        "text": format!(
                            "Sub-task for @{}: {}",
                            s(part, "/agent").unwrap_or("agent"),
                            crate::redact::redact_text(desc)
                        ),
                    }),
                );
                d.turn_id = Some(turn);
                log.upsert(d, publish);
            }
            // step-start / step-finish (tokens come with the message), snapshots, patches,
            // agent mentions: nothing to show of their own.
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_text(
        &self,
        kind: &'static str,
        pid: &str,
        msg: &str,
        text: &str,
        streaming: bool,
        log: &mut SessionLog,
        publish: bool,
    ) {
        if text.is_empty() && !streaming {
            return;
        }
        let summary = self.messages.get(msg).is_some_and(|m| m.summary);
        let kind = if kind == "assistant_message" && summary {
            "system"
        } else {
            kind
        };
        let data = if kind == "system" {
            json!({ "subtype": "compact_summary", "text": clip(text, TEXT_LIMIT).0 })
        } else if kind == "assistant_message" {
            let model = self.messages.get(msg).and_then(|m| m.model.clone());
            json!({ "text": clip(text, TEXT_LIMIT).0, "model": model })
        } else {
            json!({ "text": clip(text, REASONING_LIMIT).0, "summary": false })
        };
        let mut d = EventDraft::new(
            format!("ocp:{pid}"),
            kind,
            ts_of(self.messages.get(msg).and_then(|m| m.created_ms)),
            data,
        );
        d.streaming = streaming;
        d.turn_id = Some(self.turn_of(msg));
        log.upsert(d, publish);
    }

    /// `message.part.delta`: streamed text of a text / reasoning part.
    pub fn delta(
        &mut self,
        pid: &str,
        field: &str,
        delta: &str,
        log: &mut SessionLog,
        publish: bool,
    ) {
        if field != "text" {
            return;
        }
        let Some((kind, msg, text)) = self.texts.get_mut(pid) else {
            return;
        };
        text.push_str(delta);
        let (kind, msg, text) = (*kind, msg.clone(), text.clone());
        self.emit_text(kind, pid, &msg, &text, true, log, publish);
    }

    fn tool(
        &mut self,
        part: &Value,
        pid: &str,
        msg: &str,
        turn: &str,
        log: &mut SessionLog,
        publish: bool,
    ) {
        let tool = s(part, "/tool").unwrap_or("tool").to_string();
        let call = s(part, "/callID").unwrap_or(pid).to_string();
        let state = part.get("state").cloned().unwrap_or(Value::Null);
        let raw_input = state.get("input").cloned().unwrap_or_else(|| json!({}));
        let status = tool_status(&state);
        self.tools
            .insert(call.clone(), (pid.to_string(), msg.to_string(), status));
        let input = normalized_input(&tool, &raw_input);
        let cwd = self.cwd.clone();
        let title = tool_title(&tool, &raw_input, s(&state, "/title"), cwd.as_deref());
        let start = state.pointer("/time/start").and_then(Value::as_i64);
        let end = state.pointer("/time/end").and_then(Value::as_i64);
        let ts = ts_of(start.or_else(|| self.messages.get(msg).and_then(|m| m.created_ms)));
        let mut data = json!({
            "callId": call,
            "name": tool,
            "title": title,
            "category": category(&tool),
            "input": input,
            "status": status,
        });
        if let Some(code) = state.pointer("/metadata/exit").and_then(Value::as_i64) {
            data["exitCode"] = json!(code);
        }
        if let Some(e) = end {
            data["finishedAt"] = json!(crate::util::ms_to_rfc3339(e));
        }
        if tool == "read" {
            if let Some(p) = raw_input.get("filePath").and_then(Value::as_str) {
                let mut f = json!({ "path": rel_path(p, cwd.as_deref()) });
                if let Some(o) = raw_input.get("offset").and_then(Value::as_u64) {
                    f["offset"] = json!(o);
                }
                if let Some(l) = raw_input.get("limit").and_then(Value::as_u64) {
                    f["limit"] = json!(l);
                }
                data["files"] = json!([f]);
            }
        }
        let tc = format!("tc:{call}");
        let mut d = EventDraft::new(tc.clone(), "tool_call", ts.clone(), data);
        d.turn_id = Some(turn.to_string());
        log.upsert(d, publish);

        match tool.as_str() {
            "todowrite" => {
                if let Some(todos) = raw_input.get("todos").and_then(Value::as_array) {
                    let items: Vec<Value> = todos
                        .iter()
                        .map(|t| {
                            json!({
                                "text": crate::redact::redact_text(t.get("content").and_then(Value::as_str).unwrap_or_default()),
                                "status": match t.get("status").and_then(Value::as_str) {
                                    Some("in_progress") => "in_progress",
                                    Some("completed" | "cancelled") => "completed",
                                    _ => "pending",
                                },
                            })
                        })
                        .collect();
                    let mut p = EventDraft::new(
                        format!("plan:{call}"),
                        "plan",
                        ts.clone(),
                        json!({ "items": items }),
                    );
                    p.parent_id = Some(tc.clone());
                    p.turn_id = Some(turn.to_string());
                    log.upsert(p, publish);
                }
            }
            "task" => {
                if let Some(child) = s(&state, "/metadata/sessionId") {
                    self.subagents.insert(child.to_string(), call.clone());
                    let sa_status = match status {
                        "completed" => "completed",
                        "failed" | "denied" => "failed",
                        "interrupted" => "interrupted",
                        _ => "running",
                    };
                    let mut sa = json!({
                        "agentId": child,
                        "description": crate::redact::redact_text(
                            raw_input.get("description").and_then(Value::as_str).unwrap_or("Sub-agent")),
                        "agentType": raw_input.get("subagent_type").and_then(Value::as_str).unwrap_or("subagent"),
                        "model": s(&state, "/metadata/model/modelID"),
                        "background": false,
                        "status": sa_status,
                        "callId": call,
                    });
                    if let Some(p) = raw_input.get("prompt").and_then(Value::as_str) {
                        sa["prompt"] = json!(crate::redact::redact_text(&clip(p, 2000).0));
                    }
                    if let (Some(a), Some(b)) = (start, end) {
                        sa["durationMs"] = json!((b - a).max(0));
                        sa["finishedAt"] = json!(crate::util::ms_to_rfc3339(b));
                    }
                    if let Some(out) = s(&state, "/output").filter(|_| status == "completed") {
                        let r = crate::redact::redact_text(&task_result(out));
                        let (shown, cut) = clip(&r, 600);
                        sa["result"] = json!(shown);
                        sa["summary"] = json!(clip(&r, 200).0);
                        sa["resultTruncated"] = json!(cut);
                    }
                    let mut d = EventDraft::new(format!("sa:{call}"), "subagent", ts.clone(), sa);
                    d.parent_id = Some(tc.clone());
                    d.turn_id = Some(turn.to_string());
                    log.upsert(d, publish);
                }
            }
            "question" => {
                // The live request (`question.asked`) is recorded by the session itself under the
                // same id; once the tool finishes, the answers it recorded resolve it here.
                if matches!(status, "completed" | "failed" | "interrupted" | "denied") {
                    let id = format!("q:{call}");
                    let existing = log.get(&id).map(|e| e.data.clone());
                    let mut q = existing.unwrap_or_else(|| question_data(&raw_input, None));
                    q["resolved"] = json!(true);
                    if q.get("decision").is_none() {
                        q["decision"] = json!(if status == "completed" {
                            "answer"
                        } else {
                            "cancelled"
                        });
                    }
                    if let Some(answers) =
                        state.pointer("/metadata/answers").and_then(Value::as_array)
                    {
                        let map = answers_map(&q, answers);
                        model::record_answers(&mut q, &map);
                    }
                    let mut d = EventDraft::new(id, "question", ts.clone(), q);
                    d.parent_id = Some(tc.clone());
                    d.turn_id = Some(turn.to_string());
                    log.upsert(d, publish);
                }
            }
            _ => {}
        }

        if !matches!(status, "completed" | "failed" | "interrupted" | "denied") {
            return;
        }
        if status == "completed" {
            self.file_changes(&tool, &call, &raw_input, &state, &ts, turn, log, publish);
        }
        let out = if status == "completed" {
            s(&state, "/output").unwrap_or_default().to_string()
        } else {
            s(&state, "/error").unwrap_or_default().to_string()
        };
        let out = crate::redact::redact_text(&out);
        let (p, truncated) = clip(&out, RESULT_LIMIT);
        let mut rd = json!({
            "callId": call, "isError": status != "completed", "text": p,
            "truncated": truncated, "bytes": out.len(),
        });
        if let Some(code) = state.pointer("/metadata/exit").and_then(Value::as_i64) {
            rd["exitCode"] = json!(code);
        }
        let mut r = EventDraft::new(
            format!("res:{call}"),
            "tool_result",
            ts_of(end.or(start)),
            rd,
        );
        if truncated {
            r.payload = Some(out);
        }
        r.parent_id = Some(tc);
        r.turn_id = Some(turn.to_string());
        log.upsert(r, publish);
    }

    #[allow(clippy::too_many_arguments)]
    fn file_changes(
        &self,
        tool: &str,
        call: &str,
        input: &Value,
        state: &Value,
        ts: &str,
        turn: &str,
        log: &mut SessionLog,
        publish: bool,
    ) {
        let cwd = self.cwd.as_deref();
        let mut changes: Vec<(String, &'static str, String)> = Vec::new();
        match tool {
            "edit" | "multiedit" => {
                if let (Some(p), Some(diff)) = (
                    input.get("filePath").and_then(Value::as_str),
                    s(state, "/metadata/filediff/patch").or_else(|| s(state, "/metadata/diff")),
                ) {
                    changes.push((p.to_string(), "modify", diff.to_string()));
                }
            }
            "write" => {
                if let (Some(p), Some(c)) = (
                    input.get("filePath").and_then(Value::as_str),
                    input.get("content").and_then(Value::as_str),
                ) {
                    let existed =
                        state.pointer("/metadata/exists").and_then(Value::as_bool) == Some(true);
                    let shown = rel_path(p, cwd);
                    let (diff, _, _) = model::unified_diff(&shown, None, c);
                    changes.push((p.to_string(), if existed { "modify" } else { "add" }, diff));
                }
            }
            _ => {
                // apply_patch and others: whatever per-file diffs the tool reported.
                for f in state
                    .pointer("/metadata/files")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let path = f
                        .get("filePath")
                        .or_else(|| f.get("file"))
                        .or_else(|| f.get("path"))
                        .and_then(Value::as_str);
                    let diff = f
                        .get("patch")
                        .or_else(|| f.get("diff"))
                        .and_then(Value::as_str);
                    if let (Some(p), Some(d)) = (path, diff) {
                        let change = match f.get("type").and_then(Value::as_str) {
                            Some("add") => "add",
                            Some("delete") => "delete",
                            _ => "modify",
                        };
                        changes.push((p.to_string(), change, d.to_string()));
                    }
                }
                if changes.is_empty() && tool == "apply_patch" {
                    if let Some(d) = s(state, "/metadata/diff") {
                        changes.push((String::from("patch"), "modify", d.to_string()));
                    }
                }
            }
        }
        for (i, (path, change, diff)) in changes.into_iter().enumerate() {
            let shown = rel_path(&path, cwd);
            let redacted = crate::redact::redact_text(&diff);
            let (additions, deletions) = model::diff_stats(&redacted);
            let (p, truncated) = clip(&redacted, DIFF_LIMIT);
            let mut f = EventDraft::new(
                format!("fc:{call}:{i}"),
                "file_change",
                ts.to_string(),
                json!({
                    "callId": call,
                    "path": crate::redact::redact_text(&shown),
                    "change": change,
                    "diff": p,
                    "additions": additions,
                    "deletions": deletions,
                    "truncated": truncated,
                }),
            );
            if truncated {
                f.payload = Some(redacted);
            }
            f.parent_id = Some(format!("tc:{call}"));
            f.turn_id = Some(turn.to_string());
            log.upsert(f, publish);
        }
    }

    /// Call id of a tool part, by its part id (for permission requests naming the call).
    pub fn call_title(&self, call: &str, log: &SessionLog) -> Option<String> {
        log.get(&format!("tc:{call}"))
            .and_then(|e| e.data.get("title").and_then(Value::as_str))
            .map(String::from)
    }
}

/// The phone's question card for OpenCode's `question` tool input (`questions[{question, header,
/// options[{label, description}], multiple, custom}]`); `request_id` once the live request is known.
pub fn question_data(input: &Value, request_id: Option<&str>) -> Value {
    let questions: Vec<Value> = input
        .get("questions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(i, q)| {
            let options: Vec<Value> = q
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|o| {
                    json!({
                        "label": o.get("label").and_then(Value::as_str).unwrap_or_default(),
                        "description": crate::redact::redact_text(o.get("description").and_then(Value::as_str).unwrap_or_default()),
                    })
                })
                .collect();
            json!({
                "id": format!("q{i}"),
                "header": q.get("header").and_then(Value::as_str).unwrap_or_default(),
                "question": crate::redact::redact_text(q.get("question").and_then(Value::as_str).unwrap_or_default()),
                "multiSelect": q.get("multiple").and_then(Value::as_bool).unwrap_or(false),
                "allowOther": q.get("custom").and_then(Value::as_bool).unwrap_or(true),
                "required": true,
                "options": options,
            })
        })
        .collect();
    let mut d = json!({ "questions": questions, "resolved": false });
    if let Some(r) = request_id {
        d["requestId"] = json!(r);
    }
    d
}

/// OpenCode's answers (`[[label, …], …]`, in question order) keyed by the card's question ids.
pub fn answers_map(q: &Value, answers: &[Value]) -> Value {
    let ids: Vec<String> = q
        .get("questions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|x| {
            x.get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    let mut m = serde_json::Map::new();
    for (i, a) in answers.iter().enumerate() {
        let key = ids.get(i).cloned().unwrap_or_else(|| format!("q{i}"));
        let vals: Vec<Value> = a
            .as_array()
            .map(|x| x.to_vec())
            .unwrap_or_else(|| vec![a.clone()]);
        let multi = q
            .pointer(&format!("/questions/{i}/multiSelect"))
            .and_then(Value::as_bool)
            == Some(true);
        let v = if multi || vals.len() > 1 {
            Value::Array(vals)
        } else {
            vals.into_iter().next().unwrap_or(Value::Null)
        };
        m.insert(key, v);
    }
    Value::Object(m)
}

/// The phone's answers (keyed by question id; a string or an array of strings) in OpenCode's
/// order (`[[label, …], …]`). A question left out is answered with nothing.
pub fn answers_for_opencode(q: &Value, answers: &Value) -> Vec<Vec<String>> {
    q.get("questions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|x| {
            let id = x.get("id").and_then(Value::as_str).unwrap_or_default();
            let text = x
                .get("question")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let a = answers.get(id).or_else(|| answers.get(text));
            match a {
                Some(Value::Array(v)) => v
                    .iter()
                    .filter_map(|e| e.as_str().map(String::from))
                    .filter(|e| !e.is_empty())
                    .collect(),
                Some(Value::String(s)) if !s.is_empty() => vec![s.clone()],
                _ => Vec::new(),
            }
        })
        .collect()
}

/// Replay helper: a message row (`id`, `data`) and its part rows in OpenCode's order.
pub fn feed_rows(
    mapper: &mut OcMapper,
    messages: &[(String, Value)],
    parts: &[(String, String, Value)],
    log: &mut SessionLog,
    publish: bool,
) {
    let mut by_msg: HashMap<&str, Vec<&(String, String, Value)>> = HashMap::new();
    for p in parts {
        by_msg.entry(p.1.as_str()).or_default().push(p);
    }
    for (id, data) in messages {
        let mut info = data.clone();
        info["id"] = json!(id);
        // Parts first need the message's role; usage / errors come after its parts.
        let mut pending = info.clone();
        if let Some(t) = pending.get_mut("time").and_then(Value::as_object_mut) {
            t.remove("completed");
        }
        mapper.message(&pending, log, publish);
        if let Some(ps) = by_msg.get_mut(id.as_str()) {
            ps.sort_by(|a, b| a.0.cmp(&b.0));
            for (pid, mid, pdata) in ps.iter().map(|p| (&p.0, &p.1, &p.2)) {
                let mut part = pdata.clone();
                part["id"] = json!(pid);
                part["messageID"] = json!(mid);
                mapper.part(&part, log, publish);
            }
        }
        mapper.message(&info, log, publish);
    }
    // Parts of messages that were not in this batch (a part updated later).
    let known: std::collections::HashSet<&str> = messages.iter().map(|m| m.0.as_str()).collect();
    let mut rest: Vec<&(String, String, Value)> = parts
        .iter()
        .filter(|p| !known.contains(p.1.as_str()))
        .collect();
    rest.sort_by(|a, b| a.0.cmp(&b.0));
    for (pid, mid, pdata) in rest.into_iter().map(|p| (&p.0, &p.1, &p.2)) {
        let mut part = pdata.clone();
        part["id"] = json!(pid);
        part["messageID"] = json!(mid);
        mapper.part(&part, log, publish);
    }
}

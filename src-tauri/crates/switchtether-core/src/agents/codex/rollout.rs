//! Codex rollout (`~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl`) parser →
//! normalized events. Rollout lines are `{timestamp, type, payload}` with
//! `type` ∈ `session_meta`, `response_item`, `event_msg`, `turn_context`,
//! `compacted`. Response items are the canonical conversation; selected
//! `event_msg`s add usage/abort information. Unknown shapes are ignored.

use std::collections::HashMap;

use serde_json::{json, Value};

use super::commands::{self, Classified};
use crate::agents::model::{
    diff_stats, is_encrypted_blob, preview, tool_category, tool_title, EventDraft,
};

/// Tools that run a shell command (their `CommandExecution` items follow them).
const SHELL_TOOLS: &[&str] = &[
    "shell",
    "shell_command",
    "exec_command",
    "local_shell",
    "unified_exec",
    "container.exec",
    "exec",
];

/// Longest sub-agent answer kept on its row.
const SUBAGENT_RESULT_LIMIT: usize = 4000;

/// A multi-agent v2 child (`spawn_agent {task_name, message}`), known by its agent path
/// (`/root/<task>`). Its row is `cx-sa-<thread id>` so the hub can open the child's rollout.
struct PathAgent {
    event_id: String,
    parent: Option<String>,
    data: Value,
    ts: String,
    turn: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UserRecord {
    Response,
    Legacy,
    Item,
    Agent,
}

struct UserMessage {
    records: Vec<UserRecord>,
    draft: EventDraft,
}

#[derive(Default)]
pub struct CodexParser {
    n: u64,
    calls: HashMap<String, (String, Value, String)>,
    /// Shell calls still running, oldest first, and what their commands do so far.
    open_shell: Vec<String>,
    classified: HashMap<String, Classified>,
    /// Raw outputs already represented by a structured item, and idle `sleep` calls.
    hidden_calls: std::collections::HashSet<String>,
    // In code mode a single exec/wait wrapper can produce many independent UI items.
    // Delay its raw representation until we know there were no displayable steps.
    wrappers: Vec<(String, bool)>,
    compacted_pending: bool,
    /// Model-facing copies omit UI fields (e.g. async questions).
    last_ui_answer: Option<String>,
    last_user: Option<UserMessage>,
    native_usage: Option<String>,
    has_goal: bool,
    voice: super::desktop::Voice,
    subagents: HashMap<String, (String, Value)>,
    /// v2 children by agent path.
    path_agents: HashMap<String, PathAgent>,
    /// `spawn_agent` inputs by call id (the call may complete before the child is announced).
    spawn_inputs: HashMap<String, Value>,
    /// Agent path of this thread (`/root` for a top-level thread).
    own_path: Option<String>,
    meta_seen: bool,
    /// A child's rollout starts with a copy of the parent's history (it is a fork); that part
    /// is skipped until the child's own records begin.
    inherited: bool,
    current_turn: Option<String>,
    turn_from_log: bool,
    pub thread_id: Option<String>,
    pub cwd: Option<String>,
    pub originator: Option<String>,
    pub cli_version: Option<String>,
    pub model: Option<String>,
    pub git_branch: Option<String>,
    pub first_ts: Option<String>,
    pub last_ts: Option<String>,
    pub title: Option<String>,
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(|x| x.as_str()).map(|x| x.to_string())
}

fn message_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|b| s(b, "text"))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Context Codex writes into the history as a `user` message although the user never typed it:
/// the environment, AGENTS.md, permission and plugin notes, a Desktop page or automation
/// heartbeat, the marker of an interrupted turn, the reply record of a question card. Codex's
/// own front ends show none of it. Besides the known prefixes, any message that is one whole
/// `<tag>…</tag>` block is such a record (Codex adds new ones over time).
pub(crate) fn is_injected_context(text: &str) -> bool {
    let t = text.trim();
    const PREFIXES: &[&str] = &[
        "<environment_context>",
        "<user_instructions>",
        "# AGENTS.md instructions",
        "<permissions instructions>",
        "<developer_instructions>",
        "<turn_aborted>",
        "<user_shell_command>",
        "<subagent_notification>",
        "<recommended_plugins>",
        "<external_codex_apps_open_page>",
        "<send_user_message_question_reply>",
        "<heartbeat>",
        "<realtime_delegation>",
        "<skill>",
    ];
    if PREFIXES.iter().any(|p| t.starts_with(p)) {
        return true;
    }
    // Image wrappers around an attached picture carry no text of their own.
    if t == "<image>"
        || t == "</image>"
        || (t.starts_with("<image name=") && t.ends_with('>') && !t.contains('\n'))
    {
        return true;
    }
    whole_tag_block(t)
}

/// `<name …>…</name>` spanning the whole message, with a tag name Codex uses for records
/// (lowercase letters, digits, `_`, `-`).
fn whole_tag_block(t: &str) -> bool {
    let Some(rest) = t.strip_prefix('<') else {
        return false;
    };
    let name: String = rest
        .chars()
        .take_while(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_' || *c == '-')
        .collect();
    if name.len() < 3 || !name.contains('_') {
        return false;
    }
    let after = &rest[name.len()..];
    (after.starts_with('>') || after.starts_with(' ')) && t.ends_with(&format!("</{name}>"))
}

/// What the user typed, from a message Codex Desktop / the IDE extension wrapped with context
/// ("# Files mentioned by the user:" …, "# Context from my IDE setup:" … then
/// "## My request for Codex:"): the request, with the mentioned files listed after it.
pub(crate) fn strip_ide_context(text: &str) -> String {
    // Also an `<in-app-browser-context …>` block of Codex Desktop's browser before the request.
    const MARK: &str = "## My request for Codex:";
    let t = text.trim_start();
    if !(t.starts_with('#') || t.starts_with('<')) {
        return text.to_string();
    }
    let Some(at) = t.rfind(MARK) else {
        return text.to_string();
    };
    let request = t[at + MARK.len()..].trim();
    if !t.starts_with("# Files mentioned by the user") {
        return request.to_string();
    }
    let files: Vec<&str> = t[..at]
        .lines()
        .filter_map(|l| l.strip_prefix("## "))
        .filter_map(|l| l.split_once(": ").map(|(_, path)| path.trim()))
        .filter(|p| !p.is_empty())
        .collect();
    if files.is_empty() {
        request.to_string()
    } else {
        format!("{request}\n\n{}", files.join("\n"))
    }
}

/// The text to show for a user message, or `None` when it is injected context.
pub(crate) fn user_display_text(text: &str) -> Option<String> {
    if let Some(raw) = text
        .trim()
        .strip_prefix("<send_user_message_question_reply>")
        .and_then(|v| v.strip_suffix("</send_user_message_question_reply>"))
    {
        // Desktop stores an asynchronous reply as an envelope in both representations.
        // Keep only the answer the user submitted. Other injected records stay hidden.
        let replies: Vec<Value> = serde_json::from_str(raw).ok()?;
        let mut answers = Vec::new();
        for reply in replies {
            let id: Value = serde_json::from_str(reply["questionItemId"].as_str()?).ok()?;
            if id[0] != "request_user_input_async" || reply["isSecret"] == true {
                return None;
            }
            let answer = reply["answer"].as_str()?.trim();
            if !answer.is_empty() {
                answers.push(answer.to_owned());
            }
        }
        return (!answers.is_empty()).then(|| answers.join("\n"));
    }
    if is_injected_context(text) {
        return None;
    }
    let t = strip_ide_context(text);
    let t = t.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// Convert an `apply_patch` envelope into per-file unified diffs:
/// `(path, old_path, kind, diff)`.
pub fn apply_patch_to_diffs(patch: &str) -> Vec<(String, Option<String>, &'static str, String)> {
    let mut out: Vec<(String, Option<String>, &'static str, String)> = Vec::new();
    let mut cur: Option<(String, Option<String>, &'static str, String)> = None;
    for line in patch.lines() {
        let header = [
            ("*** Update File: ", "modify"),
            ("*** Add File: ", "add"),
            ("*** Delete File: ", "delete"),
        ]
        .iter()
        .find_map(|(p, k)| {
            line.strip_prefix(p)
                .map(|rest| (rest.trim().to_string(), *k))
        });
        if let Some((path, kind)) = header {
            if let Some(c) = cur.take() {
                out.push(c);
            }
            let head = match kind {
                "add" => format!("--- /dev/null\n+++ b/{path}\n"),
                "delete" => format!("--- a/{path}\n+++ /dev/null\n"),
                _ => format!("--- a/{path}\n+++ b/{path}\n"),
            };
            cur = Some((path, None, kind, head));
            continue;
        }
        if let Some(rest) = line.strip_prefix("*** Move to: ") {
            if let Some(c) = cur.as_mut() {
                let dest = rest.trim().to_string();
                let old = std::mem::replace(&mut c.0, dest.clone());
                c.1 = Some(old);
                c.2 = "rename";
                c.3.push_str(&format!("rename to {dest}\n"));
            }
            continue;
        }
        if line.starts_with("*** Begin Patch")
            || line.starts_with("*** End Patch")
            || line.starts_with("*** End of File")
        {
            continue;
        }
        if let Some(c) = cur.as_mut() {
            if line.starts_with("@@") {
                c.3.push_str(if line.trim() == "@@" { "@@ @@" } else { line });
                c.3.push('\n');
            } else {
                c.3.push_str(line);
                c.3.push('\n');
            }
        }
    }
    if let Some(c) = cur.take() {
        out.push(c);
    }
    out
}

impl CodexParser {
    pub fn new() -> Self {
        Self::default()
    }

    fn next_id(&mut self, prefix: &str) -> String {
        self.n += 1;
        format!("{prefix}{}", self.n)
    }

    pub fn feed(&mut self, rec: &Value) -> Vec<EventDraft> {
        let ts = s(rec, "timestamp").unwrap_or_else(crate::util::now_rfc3339);
        if rec.get("timestamp").is_some() {
            if self.first_ts.is_none() {
                self.first_ts = Some(ts.clone());
            }
            self.last_ts = Some(ts.clone());
        }
        let payload = rec.get("payload").unwrap_or(&Value::Null);
        let ty = rec.get("type").and_then(|t| t.as_str());
        if self.inherited && ty != Some("session_meta") {
            if self.is_own_start(ty, payload) {
                self.inherited = false;
            }
            return vec![];
        }
        let mut out = match ty {
            Some("session_meta") => {
                let meta = payload.get("meta").unwrap_or(payload);
                let id = s(meta, "id");
                // A forked child's rollout repeats the parent's `session_meta` after its own.
                if self.meta_seen && id.is_some() && id != self.thread_id {
                    return vec![];
                }
                self.thread_id = id.or(self.thread_id.take());
                self.cwd = s(meta, "cwd").or(self.cwd.take());
                self.originator = s(meta, "originator").or(self.originator.take());
                self.cli_version = s(meta, "cli_version").or(self.cli_version.take());
                if let Some(g) = payload.get("git").or(meta.get("git")) {
                    self.git_branch = s(g, "branch").or(self.git_branch.take());
                }
                if !self.meta_seen {
                    let spawn = meta.pointer("/source/subagent/thread_spawn");
                    self.own_path =
                        s(meta, "agent_path").or_else(|| spawn.and_then(|t| s(t, "agent_path")));
                    self.inherited = spawn.is_some() && s(meta, "forked_from_id").is_some();
                }
                self.meta_seen = true;
                vec![]
            }
            Some("turn_context") => {
                self.model = s(payload, "model").or(self.model.take());
                self.cwd = s(payload, "cwd").or(self.cwd.take());
                vec![]
            }
            Some("response_item") => self.response_item(payload, &ts),
            Some("event_msg") => self.event_msg(payload, &ts),
            Some("token_usage_record") => self.record_usage(payload, &ts),
            Some("realtime_item") => self
                .voice
                .item(payload.get("item").unwrap_or(payload), true, &ts)
                .into_iter()
                .collect(),
            Some("compacted") => {
                self.compacted_pending = true;
                let id = self.next_id("cx-compact-");
                vec![EventDraft::new(
                    id,
                    "system",
                    ts,
                    json!({ "subtype": "compacted", "text": "Conversation compacted" }),
                )]
            }
            _ => vec![],
        };
        for draft in &mut out {
            if draft.turn_id.is_none() && draft.id != super::GOAL_ID {
                draft.turn_id = self.current_turn.clone();
            }
            super::redact_event(draft);
        }
        out
    }

    /// First record that belongs to a forked child itself: Codex applies the child's thread
    /// settings (`thread_settings_applied` with its own id) right after the inherited history.
    /// Only the own id is unambiguous: a grandchild's inherited part contains its parent's
    /// "newly spawned child agent" note and turns.
    fn is_own_start(&self, ty: Option<&str>, p: &Value) -> bool {
        ty == Some("event_msg")
            && p.get("type").and_then(Value::as_str) == Some("thread_settings_applied")
            && s(p, "thread_id").is_some()
            && s(p, "thread_id") == self.thread_id
    }

    fn my_path(&self) -> &str {
        self.own_path.as_deref().unwrap_or("/root")
    }

    /// `event_msg/item_completed` with a `SubAgentActivity` item: a v2 child started, finished,
    /// or changed state. `started` carries the spawning call id and the child's thread id.
    fn subagent_activity(&mut self, item: &Value, ts: &str) -> Vec<EventDraft> {
        let Some(path) = s(item, "agent_path") else {
            return vec![];
        };
        let thread = s(item, "agent_thread_id");
        let kind = s(item, "kind").unwrap_or_default();
        // `interacted` (this thread sent that agent mail, also its own parent) and kinds not
        // known yet change nothing.
        let status = match kind.as_str() {
            "started" | "running" | "resumed" => "running",
            "completed" | "shutdown" | "closed" => "completed",
            "interrupted" | "cancelled" | "canceled" => "interrupted",
            "errored" | "failed" => "failed",
            _ => return vec![],
        };
        if kind == "started" {
            let call = s(item, "id");
            let input = call
                .as_ref()
                .and_then(|c| self.spawn_inputs.get(c))
                .cloned()
                .unwrap_or(Value::Null);
            let parent = call
                .as_ref()
                .filter(|c| self.spawn_inputs.contains_key(*c))
                .map(|c| format!("cx-tc-{c}"));
            self.ensure_path_agent(&path, thread.as_deref(), parent, &input, ts);
            if let Some(a) = self.path_agents.get_mut(&path) {
                if let Some(m) = s(item, "model") {
                    a.data["model"] = json!(m);
                }
                a.data["callId"] = json!(call);
            }
        }
        // Only children this thread started have rows.
        let Some(a) = self.path_agents.get_mut(&path) else {
            return vec![];
        };
        if let Some(t) = thread {
            a.data["agentId"] = json!(t);
        }
        // A finished child stays finished; a later `started` (resume) runs it again.
        a.data["status"] = json!(status);
        if status != "running" {
            a.data["finishedAt"] = json!(ts);
        }
        vec![Self::path_agent_draft(a)]
    }

    fn ensure_path_agent(
        &mut self,
        path: &str,
        thread: Option<&str>,
        parent: Option<String>,
        input: &Value,
        ts: &str,
    ) {
        if let Some(a) = self.path_agents.get_mut(path) {
            if a.parent.is_none() {
                a.parent = parent;
            }
            return;
        }
        let description = s(input, "message")
            .filter(|m| !is_encrypted_blob(m) && !m.trim().is_empty())
            .map(|m| preview(m.trim(), 160).0)
            .or_else(|| s(input, "task_name"))
            .unwrap_or_else(|| path.rsplit('/').next().unwrap_or(path).to_string());
        let event_id = format!("cx-sa-{}", thread.unwrap_or(path));
        self.path_agents.insert(
            path.to_string(),
            PathAgent {
                event_id,
                parent,
                data: json!({
                    "agentId": thread.unwrap_or(path),
                    "agentPath": path,
                    "description": description,
                    "agentType": s(input, "agent_type"),
                    "background": true,
                    "status": "running",
                }),
                ts: ts.to_string(),
                turn: self.current_turn.clone(),
            },
        );
    }

    fn path_agent_draft(a: &PathAgent) -> EventDraft {
        let mut d = EventDraft::new(a.event_id.clone(), "subagent", a.ts.clone(), a.data.clone());
        d.parent_id = a.parent.clone();
        d.turn_id = a.turn.clone();
        d
    }

    /// `response_item/agent_message`: v2 inter-agent mail. Its plain part is a header
    /// (`Message Type: …\nTask name: …\nSender: …\nPayload:\n<text>`); the payload may instead
    /// be encrypted. A child's answer updates its row; a task sent to this thread is shown like
    /// a prompt. Mail this thread sends is skipped (it also writes it as its own message).
    fn agent_message(&mut self, p: &Value, ts: &str) -> Vec<EventDraft> {
        let author = s(p, "author").unwrap_or_default();
        let recipient = s(p, "recipient").unwrap_or_default();
        if recipient != self.my_path() || author == recipient {
            return vec![];
        }
        let plain: String = p
            .get("content")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter(|b| b.get("type").and_then(Value::as_str) != Some("encrypted_content"))
                    .filter_map(|b| s(b, "text"))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        let (header, payload) = match plain.split_once("Payload:") {
            Some((h, rest)) => (h.to_string(), rest.trim().to_string()),
            None => (String::new(), plain.trim().to_string()),
        };
        let msg_type = header
            .lines()
            .find_map(|l| l.strip_prefix("Message Type:"))
            .map(|t| t.trim().to_string())
            .unwrap_or_default();
        let payload = Some(payload).filter(|t| !t.is_empty() && !is_encrypted_blob(t));
        if let Some(a) = self.path_agents.get_mut(&author) {
            match msg_type.as_str() {
                "FINAL_ANSWER" => {
                    // Codex reports an ending that is not a success as a final answer too.
                    let p = payload.as_deref().unwrap_or("");
                    let status =
                        if p.starts_with("Agent errored") || p.starts_with("Agent was not found") {
                            "failed"
                        } else if p.starts_with("Agent interrupted") {
                            "interrupted"
                        } else {
                            "completed"
                        };
                    a.data["status"] = json!(status);
                    a.data["finishedAt"] = json!(ts);
                    if let Some(t) = &payload {
                        let (r, truncated) = preview(t, SUBAGENT_RESULT_LIMIT);
                        a.data["result"] = json!(r);
                        a.data["resultTruncated"] = json!(truncated);
                        a.data["summary"] = json!(preview(t.lines().next().unwrap_or(""), 300).0);
                    }
                }
                _ => {
                    if let Some(t) = &payload {
                        a.data["summary"] = json!(preview(t.lines().next().unwrap_or(""), 300).0);
                    }
                }
            }
            return vec![Self::path_agent_draft(a)];
        }
        // A task (or follow-up) for this thread from its parent.
        match payload {
            Some(t) => {
                let mut out = self.user_message(t, vec![], 0, UserRecord::Agent, ts);
                for d in &mut out {
                    d.data["source"] = json!("agent");
                    d.data["from"] = json!(author);
                }
                out
            }
            None => {
                let id = self.next_id("cx-mail-");
                vec![EventDraft::new(
                    id,
                    "system",
                    ts,
                    json!({ "subtype": "agent_message", "text": format!("Task from {author}") }),
                )]
            }
        }
    }

    fn user_message(
        &mut self,
        text: String,
        images: Vec<Value>,
        image_count: usize,
        record: UserRecord,
        ts: &str,
    ) -> Vec<EventDraft> {
        let text = user_display_text(&text).unwrap_or_default();
        if text.is_empty() && image_count == 0 {
            return vec![];
        }
        if self.title.is_none() && !text.is_empty() {
            self.title = Some(preview(text.lines().next().unwrap_or(""), 120).0);
        }
        let (p, truncated) = preview(&text, 64 * 1024);
        if let Some(last) = &mut self.last_user {
            // A single prompt can be written twice, as model input and as a UI item. Pair
            // adjacent representations only, so repeated prompts within a turn survive.
            if !last.records.contains(&record)
                && !last.records.contains(&UserRecord::Agent)
                && record != UserRecord::Agent
                && (last.draft.data["text"] == p
                    || (self.turn_from_log
                        && record == UserRecord::Item
                        && last.records.contains(&UserRecord::Response)))
            {
                last.records.push(record);
                let old_count = last.draft.data["images"].as_u64().unwrap_or_default();
                let better_images = last.draft.data["imageItems"]
                    .as_array()
                    .is_none_or(|old| images.len() > old.len());
                let canonical_text =
                    record == UserRecord::Item && !p.is_empty() && last.draft.data["text"] != p;
                let update_images =
                    image_count as u64 > old_count || (!images.is_empty() && better_images);
                let native_turn = self.turn_from_log && last.draft.turn_id != self.current_turn;
                if canonical_text {
                    last.draft.data["text"] = json!(p);
                    last.draft.data["truncated"] = json!(truncated);
                }
                if update_images {
                    last.draft.data["images"] = json!(image_count.max(old_count as usize));
                    if !images.is_empty() {
                        last.draft.data["imageItems"] = json!(images);
                    }
                }
                if native_turn {
                    last.draft.turn_id = self.current_turn.clone();
                }
                if canonical_text || update_images || native_turn {
                    return vec![last.draft.clone()];
                }
                return vec![];
            }
        }
        let id = self.next_id("cx-u-");
        if !self.turn_from_log {
            self.current_turn = Some(id.clone());
        }
        let mut d = EventDraft::new(
            id,
            "user_message",
            ts,
            json!({ "text": p, "images": image_count, "imageItems": images, "source": "unknown", "truncated": truncated }),
        );
        d.turn_id = self.current_turn.clone();
        self.last_user = Some(UserMessage {
            records: vec![record],
            draft: d.clone(),
        });
        vec![d]
    }

    fn assistant_message(&mut self, item: &Value, ts: &str) -> Vec<EventDraft> {
        self.last_user = None;
        if super::desktop::hidden(item) {
            let id = s(item, "id")
                .map(|id| format!("cx-a-{id}"))
                .unwrap_or_else(|| self.next_id("cx-a-"));
            return vec![EventDraft::new(
                id,
                "assistant_message",
                ts,
                super::desktop::hidden_data(),
            )];
        }
        let text = item
            .get("content")
            .map(message_text)
            .or_else(|| s(item, "text"))
            .unwrap_or_default();
        let questions = item
            .get("questions")
            .filter(|q| q.as_array().is_some_and(|a| !a.is_empty()));
        if text.trim().is_empty() && questions.is_none() {
            return vec![];
        }
        let mut data = json!({ "text": text, "model": self.model, "phase": item.get("phase") });
        if let Some(q) = questions {
            data["questions"] = q.clone();
        }
        let id = s(item, "id")
            .map(|id| format!("cx-a-{id}"))
            .unwrap_or_else(|| self.next_id("cx-a-"));
        vec![EventDraft::new(id, "assistant_message", ts, data)]
    }

    fn response_item(&mut self, p: &Value, ts: &str) -> Vec<EventDraft> {
        let turn = self.current_turn.clone();
        let mut out = match p.get("type").and_then(|t| t.as_str()) {
            Some("message") => match p.get("role").and_then(|r| r.as_str()) {
                Some("user") => {
                    let (text, images, count) = super::user_content(&p["content"]);
                    if self.has_goal
                        && p.pointer("/internal_chat_message_metadata_passthrough/content_item_kinds/0")
                            .and_then(Value::as_str)
                            == Some("user.goal")
                        && text.trim()
                            == "<codex_internal_context source=\"user_goal\">\nUser cleared the goal.\n</codex_internal_context>"
                    {
                        self.has_goal = false;
                        return vec![super::cleared_goal_event(ts)];
                    }
                    return self.user_message(text, images, count, UserRecord::Response, ts);
                }
                Some("assistant")
                    if self.last_ui_answer.is_some() && s(p, "id") == self.last_ui_answer =>
                {
                    self.last_ui_answer = None;
                    vec![]
                }
                Some("assistant") => self.assistant_message(p, ts),
                _ => vec![],
            },
            Some("reasoning") => {
                let summary: Vec<String> = p
                    .get("summary")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| s(x, "text")).collect())
                    .unwrap_or_default();
                let content: Vec<String> = p
                    .get("content")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| s(x, "text")).collect())
                    .unwrap_or_default();
                let (text, is_summary) = if !content.is_empty() {
                    (content.join("\n\n"), false)
                } else {
                    (summary.join("\n\n"), true)
                };
                if text.trim().is_empty() {
                    return vec![];
                }
                let id = s(p, "id")
                    .map(|v| format!("cx-r-{v}"))
                    .unwrap_or_else(|| self.next_id("cx-r-"));
                vec![EventDraft::new(
                    id,
                    "reasoning",
                    ts,
                    json!({ "text": text, "summary": is_summary }),
                )]
            }
            Some("function_call") | Some("custom_tool_call") | Some("local_shell_call") => {
                self.tool_call(p, ts)
            }
            Some("function_call_output")
                if matches!(p["kind"].as_str(), Some("delegation" | "automation")) =>
            {
                let mut item = p.clone();
                item["type"] = json!("functionCallOutput");
                if item["id"].is_null() {
                    item["id"] = item["call_id"].clone();
                }
                super::desktop::display_item(&item, ts, true)
                    .into_iter()
                    .collect()
            }
            Some("function_call_output") | Some("custom_tool_call_output") => {
                self.tool_output(p, ts)
            }
            Some("agent_message") => self.agent_message(p, ts),
            Some("web_search_call") => self.web_search(p, ts),
            _ => vec![],
        };
        for d in &mut out {
            if d.turn_id.is_none() {
                d.turn_id = turn.clone();
            }
        }
        out
    }

    fn tool_call(&mut self, p: &Value, ts: &str) -> Vec<EventDraft> {
        self.last_user = None;
        let ty = p.get("type").and_then(|t| t.as_str()).unwrap_or("");
        let call_id = s(p, "call_id")
            .or_else(|| s(p, "id"))
            .unwrap_or_else(|| self.next_id("cx-call-"));
        let (name, input) = match ty {
            "local_shell_call" => (
                "local_shell".to_string(),
                p.get("action").cloned().unwrap_or(Value::Null),
            ),
            "custom_tool_call" => (
                s(p, "name").unwrap_or_default(),
                json!({ "input": p.get("input") }),
            ),
            _ => {
                let args = p.get("arguments").cloned().unwrap_or(Value::Null);
                let parsed = match &args {
                    Value::String(a) => serde_json::from_str(a).unwrap_or(json!({ "raw": a })),
                    other => other.clone(),
                };
                (s(p, "name").unwrap_or_default(), parsed)
            }
        };
        if name == "sleep" {
            self.hidden_calls.insert(call_id);
            return vec![];
        }
        let wrapper = self.turn_from_log
            && matches!(
                name.as_str(),
                "exec" | "wait" | "request_user_input_async" | "send_message_to_user_async"
            );
        let mut out = Vec::new();
        let mut input = input;
        let image_view = name == "view_image";
        let event_id = if image_view {
            format!("cx-item-{call_id}")
        } else {
            format!("cx-tc-{call_id}")
        };
        let mut data = if image_view {
            super::image_view_data(
                &call_id,
                input["path"].as_str().unwrap_or_default(),
                self.cwd.as_deref(),
                "running",
            )
        } else {
            json!({
            "callId": call_id, "name": name, "title": tool_title(&name, &input),
            "category": tool_category(&name), "input": input, "status": "running",
            })
        };
        if SHELL_TOOLS.contains(&name.as_str()) {
            let c = self.classify_call(&name, &mut input);
            data["input"] = input.clone();
            if name == "exec" {
                if let Some(cmd) = input.get("command").and_then(Value::as_str) {
                    data["title"] = json!(preview(cmd.lines().next().unwrap_or(""), 200).0);
                }
            }
            c.apply(&mut data);
            self.classified.insert(call_id.clone(), c);
            if !wrapper {
                self.open_shell.push(call_id.clone());
            }
        }
        self.calls.insert(
            call_id.clone(),
            (event_id.clone(), data.clone(), ts.to_string()),
        );
        if wrapper {
            self.wrappers.push((call_id, false));
            return out;
        }
        out.push(EventDraft::new(event_id, "tool_call", ts, data));

        if name == "spawn_agent" {
            self.spawn_inputs.insert(call_id.clone(), input.clone());
        }
        if name == "update_plan" {
            if let Some(items) = input.get("plan").and_then(|v| v.as_array()) {
                let items: Vec<Value> = items
                    .iter()
                    .map(|i| json!({ "text": i.get("step"), "status": super::managed::plan_status(i.get("status")) }))
                    .collect();
                let plan_id = match self.current_turn.as_deref() {
                    Some(t) if !t.is_empty() => format!("cx-plan-{t}"),
                    _ => format!("cx-plan-{call_id}"),
                };
                out.push(EventDraft::new(
                    plan_id,
                    "plan",
                    ts,
                    json!({ "items": items, "explanation": input.get("explanation") }),
                ));
            }
        }
        if name == "apply_patch" {
            let patch = input
                .get("input")
                .and_then(|v| v.as_str())
                .or_else(|| input.get("patch").and_then(|v| v.as_str()))
                .unwrap_or("");
            let diffs = apply_patch_to_diffs(patch);
            let paths: Vec<String> = diffs.iter().map(|d| d.0.clone()).collect();
            if !paths.is_empty() {
                let files: Vec<Value> = paths
                    .iter()
                    .map(|p| json!({ "path": commands::resolve(p, self.cwd.as_deref()) }))
                    .collect();
                let title = super::managed::edit_title(&paths);
                if let Some((_, data, _)) = self.calls.get_mut(&call_id) {
                    data["files"] = json!(files);
                    data["title"] = json!(title);
                }
                if let Some(tc) = out.first_mut() {
                    tc.data["files"] = json!(files);
                    tc.data["title"] = json!(title);
                }
            }
            for (i, (path, old_path, kind, diff)) in diffs.into_iter().enumerate() {
                let (a, d) = diff_stats(&diff);
                let (dp, trunc) = preview(&diff, 256 * 1024);
                out.push(EventDraft::new(
                    format!("fc:{call_id}:{i}"),
                    "file_change",
                    ts,
                    json!({
                        "callId": call_id, "path": path, "oldPath": old_path, "change": kind, "diff": dp,
                        "additions": a, "deletions": d, "truncated": trunc,
                    }),
                ));
            }
        }
        out
    }

    /// What a shell call's command does. A code-mode `exec` script gets the commands it runs
    /// as its `command` (and `cwd`), so the phone shows them like any shell step.
    fn classify_call(&self, name: &str, input: &mut Value) -> Classified {
        let shell = Classified {
            category: "shell",
            files: vec![],
        };
        let workdir = s(input, "workdir")
            .or_else(|| s(input, "working_directory"))
            .or_else(|| self.cwd.clone());
        let found = if name == "exec" {
            let script = input.get("input").and_then(Value::as_str).unwrap_or("");
            let Some(cmds) = commands::exec_script_commands(script) else {
                return shell;
            };
            let joined = cmds
                .iter()
                .map(|c| c.0.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            input["command"] = json!(joined);
            let cwd = cmds[0].1.clone().or(workdir);
            if let Some(c) = &cwd {
                input["cwd"] = json!(c);
            }
            let mut all: Option<Classified> = None;
            for (cmd, dir) in &cmds {
                let c = commands::classify(None, cmd, dir.as_deref().or(cwd.as_deref()))
                    .unwrap_or_else(|| shell.clone());
                match all.as_mut() {
                    Some(a) => a.merge(c),
                    None => all = Some(c),
                }
            }
            all
        } else {
            match input.get("command").or_else(|| input.get("cmd")) {
                Some(Value::Array(a)) => {
                    let argv: Vec<String> = a
                        .iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect();
                    commands::classify_argv(None, &argv, workdir.as_deref())
                }
                Some(Value::String(c)) => commands::classify(None, c, workdir.as_deref()),
                _ => None,
            }
        };
        found.unwrap_or(shell)
    }

    /// `event_msg/item_completed` with a `CommandExecution`: Codex's own parse of a command the
    /// running shell call made. Refines that call's step (category, files read).
    fn command_execution(&mut self, item: &Value, ts: &str) -> Vec<EventDraft> {
        let cwd = s(item, "cwd").map(|c| commands::file_url_to_path(&c));
        let argv: Vec<String> = match item.get("command") {
            Some(Value::Array(a)) => a
                .iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect(),
            Some(Value::String(c)) => vec![c.clone()],
            _ => vec![],
        };
        let classified = commands::classify_argv(
            item.get("parsed_cmd")
                .or_else(|| item.get("commandActions")),
            &argv,
            cwd.as_deref().or(self.cwd.as_deref()),
        );
        // In old logs a parse-only hint has no status or exit code and refines the
        // last raw call. A completed execution has its own output and identity.
        let native_id = s(item, "id");
        let hint = item.get("status").is_none()
            && item.get("exit_code").is_none()
            && item.get("aggregated_output").is_none();
        let parent = native_id
            .as_ref()
            .filter(|id| self.open_shell.contains(id))
            .or_else(|| {
                self.open_shell
                    .last()
                    .filter(|_| self.wrappers.is_empty() && (hint || self.open_shell.len() == 1))
            });
        if let Some(call_id) = parent.filter(|_| hint) {
            let (Some(m), Some((eid, data, cts)), Some(c)) = (
                self.classified.get_mut(call_id),
                self.calls.get_mut(call_id),
                classified,
            ) else {
                return vec![];
            };
            let before = m.clone();
            m.merge(c);
            if *m == before {
                return vec![];
            }
            m.apply(data);
            return vec![EventDraft::new(
                eid.as_str(),
                "tool_call",
                cts.as_str(),
                data.clone(),
            )];
        }

        let Some(id) = parent.cloned().or(native_id) else {
            return vec![];
        };
        let original = self.calls.remove(&id);
        if original.is_some() {
            self.open_shell.retain(|key| key != &id);
            self.classified.remove(&id);
            self.hidden_calls.insert(id.clone());
        }
        let command = commands::argv_to_script(&argv);
        let status = super::tool_status(item, true);
        let mut data = json!({
            "callId": id, "name": "shell", "category": "shell", "status": status,
            "title": preview(command.lines().next().unwrap_or(""), 200).0,
            "input": { "command": command, "cwd": cwd },
        });
        if let Some(c) = classified {
            c.apply(&mut data);
        }
        let mut result = super::tool_result(
            format!("cx-res-{id}"),
            &id,
            ts,
            &s(item, "aggregated_output")
                .or_else(|| s(item, "aggregatedOutput"))
                .unwrap_or_default(),
            status == "failed",
        );
        result.data["exitCode"] = item.get("exit_code").unwrap_or(&item["exitCode"]).clone();
        vec![
            EventDraft::new(
                format!("cx-tc-{id}"),
                "tool_call",
                original.as_ref().map_or(ts, |v| &v.2),
                data,
            ),
            result,
        ]
    }

    fn tool_output(&mut self, p: &Value, ts: &str) -> Vec<EventDraft> {
        let call_id = s(p, "call_id").unwrap_or_default();
        self.open_shell.retain(|c| c != &call_id);
        self.classified.remove(&call_id);
        if self.hidden_calls.remove(&call_id) {
            return vec![];
        }
        if let Some(pos) = self.wrappers.iter().position(|(id, _)| id == &call_id) {
            if self.wrappers.remove(pos).1 {
                self.calls.remove(&call_id);
                return vec![];
            }
        }
        let raw = p.get("output").unwrap_or(&Value::Null);
        // Shell outputs are often a JSON string {output, metadata:{exit_code}}.
        let (text, exit_code, success) = match raw {
            Value::String(st) => match serde_json::from_str::<Value>(st) {
                Ok(v) if v.get("output").is_some() => (
                    s(&v, "output").unwrap_or_default(),
                    v.get("metadata")
                        .and_then(|m| m.get("exit_code"))
                        .and_then(|c| c.as_i64()),
                    None,
                ),
                _ => (st.clone(), None, None),
            },
            Value::Object(_) => (
                super::output_text(raw),
                None,
                raw.get("success").and_then(|b| b.as_bool()),
            ),
            other => (super::output_text(other), None, None),
        };
        let is_error = success == Some(false) || exit_code.is_some_and(|c| c != 0);
        let image_view = self
            .calls
            .get(&call_id)
            .is_some_and(|(_, data, _)| data["name"] == "view_image");
        let mut out = Vec::new();
        if let Some((eid, mut data, cts)) = self.calls.remove(&call_id) {
            data["status"] = json!(if is_error { "failed" } else { "completed" });
            let result = match raw {
                Value::String(text) => serde_json::from_str::<Value>(text).unwrap_or(Value::Null),
                other => other.clone(),
            };
            if data["name"] == "spawn_agent" {
                // Multi-agent v2 answers with the child's path only; the child's row comes from
                // its `SubAgentActivity` (written before this output), created here if missing.
                if let Some(path) =
                    s(&result, "task_name").filter(|_| result.get("agent_id").is_none())
                {
                    if !self.path_agents.contains_key(&path) && !is_error {
                        let input = self
                            .spawn_inputs
                            .get(&call_id)
                            .cloned()
                            .unwrap_or(Value::Null);
                        self.ensure_path_agent(&path, None, Some(eid.clone()), &input, ts);
                        if let Some(a) = self.path_agents.get_mut(&path) {
                            a.data["callId"] = json!(call_id);
                            out.push(Self::path_agent_draft(a));
                        }
                    }
                }
                if let Some(id) = s(&result, "agent_id") {
                    let sa = json!({ "agentId": id, "agentType": data.pointer("/input/agent_type"),
                        "description": data.pointer("/input/message").and_then(Value::as_str).map(|t| preview(t, 160).0), "status": "running" });
                    self.subagents.insert(id.clone(), (eid.clone(), sa.clone()));
                    let mut d = EventDraft::new(format!("cx-sa-{id}"), "subagent", ts, sa);
                    d.parent_id = Some(eid.clone());
                    out.push(d);
                }
            }
            if let Some(states) = result.get("status").and_then(Value::as_object) {
                for (id, status) in states {
                    if let Some((parent, sa)) = self.subagents.get_mut(id) {
                        sa["status"] = json!(if status.get("completed").is_some() {
                            "completed"
                        } else if status.get("errored").is_some() || status == "not_found" {
                            "failed"
                        } else if status == "shutdown" {
                            "completed"
                        } else {
                            "running"
                        });
                        let mut d =
                            EventDraft::new(format!("cx-sa-{id}"), "subagent", ts, sa.clone());
                        d.parent_id = Some(parent.clone());
                        out.push(d);
                    }
                }
            }
            out.push(EventDraft::new(eid, "tool_call", cts, data));
        }
        // The file endpoint supplies the preview. Inline image data from a tool response does
        // not belong in the transcript or its full-output payload.
        let text = if image_view && !is_error {
            ""
        } else if image_view && (raw.is_array() || raw.is_object()) {
            raw["content"]
                .as_str()
                .or_else(|| raw["text"].as_str())
                .unwrap_or_default()
        } else {
            &text
        };
        let mut d = super::tool_result(format!("cx-res-{call_id}"), &call_id, ts, text, is_error);
        d.data["exitCode"] = json!(exit_code);
        out.push(d);
        out
    }

    fn generated_image(&mut self, item: &Value, ts: &str) -> Vec<EventDraft> {
        let id = s(item, "call_id")
            .or_else(|| s(item, "id"))
            .map(|id| format!("cx-img-{id}"))
            .unwrap_or_else(|| self.next_id("cx-img-"));
        let mut draft = EventDraft::new(
            id,
            "assistant_message",
            ts,
            super::generated_image_data(item),
        );
        draft.turn_id = self.current_turn.clone();
        vec![draft]
    }

    fn web_search(&mut self, item: &Value, ts: &str) -> Vec<EventDraft> {
        let call = s(item, "id").unwrap_or_else(|| self.next_id("search-"));
        let mut out = vec![EventDraft::new(
            format!("cx-w-{call}"),
            "tool_call",
            ts,
            super::web_search_data(item, &call, true),
        )];
        out.extend(super::web_result(item, &call, ts));
        out
    }

    fn record_usage(&mut self, p: &Value, ts: &str) -> Vec<EventDraft> {
        let Some(usage) = p
            .get("turn_token_usage")
            .or_else(|| p.get("usage"))
            .filter(|v| v.is_object())
        else {
            return vec![];
        };
        let turn = s(p, "turn_id").or_else(|| self.current_turn.clone());
        self.native_usage = turn.clone();
        vec![Self::usage(
            usage,
            p.pointer("/thread_token_usage/total_tokens"),
            turn,
            ts,
        )]
    }

    fn usage(usage: &Value, total: Option<&Value>, turn: Option<String>, ts: &str) -> EventDraft {
        let mut draft = EventDraft::new(
            format!("cx-usage-{}", turn.as_deref().unwrap_or_default()),
            "usage",
            ts,
            json!({
                "inputTokens": usage.get("input_tokens"),
                "outputTokens": usage.get("output_tokens"),
                "reasoningOutputTokens": usage.get("reasoning_output_tokens"),
                "cacheReadTokens": usage.get("cached_input_tokens"),
                "cacheWriteTokens": usage.get("cache_write_input_tokens"),
                "totalTokens": total,
            }),
        );
        draft.turn_id = turn;
        draft
    }

    fn completed_item(&mut self, item: &Value, ts: &str) -> Vec<EventDraft> {
        match item.get("type").and_then(Value::as_str) {
            Some("FunctionCallOutput" | "functionCallOutput" | "Sleep" | "sleep") => {
                super::desktop::display_item(item, ts, true)
                    .into_iter()
                    .collect()
            }
            Some("UserMessage" | "userMessage") => {
                let (text, images, count) = super::user_content(&item["content"]);
                self.user_message(text, images, count, UserRecord::Item, ts)
            }
            Some("AgentMessage" | "agentMessage") => {
                let drafts = self.assistant_message(item, ts);
                self.last_ui_answer = if drafts.is_empty() {
                    None
                } else {
                    s(item, "id")
                };
                drafts
            }
            Some("Reasoning" | "reasoning") => {
                let text = super::output_text(item.get("summary_text").unwrap_or(&item["summary"]));
                if text.trim().is_empty() {
                    return vec![];
                }
                let id = s(item, "id")
                    .map(|v| format!("cx-r-{v}"))
                    .unwrap_or_else(|| self.next_id("cx-r-"));
                vec![EventDraft::new(
                    id,
                    "reasoning",
                    ts,
                    json!({"text":text,"summary":true}),
                )]
            }
            Some("DynamicToolCall" | "dynamicToolCall") => {
                let Some(id) = s(item, "id") else {
                    return vec![];
                };
                let mut drafts = super::dynamic_events(item, &id, ts, true);
                if let Some((eid, _, started)) = self.calls.remove(&id) {
                    drafts[0].id = eid;
                    drafts[0].ts = started;
                    self.hidden_calls.insert(id);
                }
                drafts
            }
            Some("HookPrompt" | "hookPrompt") => {
                let text = super::output_text(&item["fragments"]);
                if text.trim().is_empty() {
                    return vec![];
                }
                let id = s(item, "id").unwrap_or_else(|| self.next_id("hook-"));
                vec![EventDraft::new(
                    format!("cx-item-{id}"),
                    "system",
                    ts,
                    json!({"subtype":"hook","text":text}),
                )]
            }
            Some("CommandExecution" | "commandExecution") => self.command_execution(item, ts),
            Some("SubAgentActivity" | "subAgentActivity") => self.subagent_activity(item, ts),
            Some("WebSearch" | "webSearch") => self.web_search(item, ts),
            Some("ImageGeneration" | "imageGeneration") => self.generated_image(item, ts),
            Some("McpToolCall" | "mcpToolCall") => self.mcp_call(item, ts),
            Some("FileChange" | "fileChange") => self.file_change(item, ts),
            Some("Plan" | "plan") => self.item_message(
                item,
                ts,
                json!({
                    "text": item.get("text"), "proposedPlan": true, "model": self.model,
                }),
            ),
            Some("ImageView" | "imageView") => {
                let Some(id) = s(item, "id") else {
                    return vec![];
                };
                let earlier = self.calls.remove(&id);
                if earlier.is_some() {
                    self.hidden_calls.insert(id.clone());
                }
                let data = super::image_view_data(
                    &id,
                    item["path"].as_str().unwrap_or_default(),
                    self.cwd.as_deref(),
                    "completed",
                );
                let started_at = earlier.as_ref().map_or(ts, |(_, _, ts)| ts.as_str());
                vec![EventDraft::new(
                    format!("cx-item-{id}"),
                    "tool_call",
                    started_at,
                    data,
                )]
            }
            Some("EnteredReviewMode" | "enteredReviewMode") => {
                let id = s(item, "id").unwrap_or_else(|| self.next_id("cx-review-"));
                let hint = s(item, "user_facing_hint")
                    .or_else(|| s(item, "review"))
                    .unwrap_or_default();
                vec![EventDraft::new(
                    format!("cx-item-{id}"),
                    "system",
                    ts,
                    json!({ "subtype": "review", "text": hint }),
                )]
            }
            Some("ExitedReviewMode" | "exitedReviewMode") => {
                let text =
                    s(item, "review").unwrap_or_else(|| super::review_text(&item["review_output"]));
                if text.trim().is_empty() {
                    vec![]
                } else {
                    self.item_message(item, ts, json!({ "text": text, "model": self.model }))
                }
            }
            Some("ContextCompaction" | "contextCompaction") => {
                if std::mem::take(&mut self.compacted_pending) {
                    return vec![];
                }
                let id = s(item, "id").unwrap_or_else(|| self.next_id("cx-compact-"));
                vec![EventDraft::new(
                    format!("cx-item-{id}"),
                    "system",
                    ts,
                    json!({ "subtype": "compacted", "text": "Conversation compacted" }),
                )]
            }
            Some("Extension" | "extension") => match item.get("kind").and_then(Value::as_str) {
                Some("image_gen.generation") => self.generated_image(item, ts),
                Some("web.search") => self.web_search(item, ts),
                _ => vec![],
            },
            _ => vec![],
        }
    }

    fn item_message(&mut self, item: &Value, ts: &str, data: Value) -> Vec<EventDraft> {
        let id = s(item, "id").unwrap_or_else(|| self.next_id("cx-item-"));
        vec![EventDraft::new(
            format!("cx-item-{id}"),
            "assistant_message",
            ts,
            data,
        )]
    }

    fn mcp_call(&mut self, item: &Value, ts: &str) -> Vec<EventDraft> {
        let Some(id) = s(item, "id") else {
            return vec![];
        };
        let original = self.calls.remove(&id);
        if original.is_some() {
            self.hidden_calls.insert(id.clone());
        }
        let call_ts = original.as_ref().map_or(ts, |(_, _, ts)| ts.as_str());
        super::mcp_events(
            format!("cx-tc-{id}"),
            format!("cx-res-{id}"),
            &id,
            call_ts,
            item,
            true,
        )
    }

    fn file_change(&mut self, item: &Value, ts: &str) -> Vec<EventDraft> {
        let Some(id) = s(item, "id") else {
            return vec![];
        };
        let changes: Vec<Value> = if let Some(changes) =
            item.get("changes").and_then(Value::as_object)
        {
            changes
                .iter()
                .map(|(path, change)| {
                    let (kind, diff) = match change.get("type").and_then(Value::as_str) {
                        Some("add") => ("add", change_content_diff(path, &change["content"], '+')),
                        Some("delete") => ("delete", change_content_diff(path, &change["content"], '-')),
                        _ => ("update", s(change, "unified_diff").unwrap_or_default()),
                    };
                    json!({ "path": path, "kind": { "type": kind }, "diff": diff, "movePath": change.get("move_path") })
                })
                .collect()
        } else if let Some(changes) = item.get("changes").and_then(Value::as_array) {
            changes.clone()
        } else {
            return vec![];
        };
        if changes.is_empty() {
            return vec![];
        }
        let original = self.calls.remove(&id);
        if original.is_some() {
            self.hidden_calls.insert(id.clone());
        }
        let status = super::tool_status(item, true);
        let mut out = super::file_change_events(
            format!("cx-tc-{id}"),
            &id,
            original.as_ref().map_or(ts, |v| &v.2),
            &changes,
            status,
        );
        let text = ["stdout", "stderr"]
            .into_iter()
            .filter_map(|key| item[key].as_str())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() {
            out.push(super::tool_result(
                format!("cx-res-{id}"),
                &id,
                ts,
                &text,
                status == "failed",
            ));
        }
        if let Some((parent, _, _)) = self.open_shell.last().and_then(|call| self.calls.get(call)) {
            if let Some(call) = out.first_mut() {
                call.parent_id = Some(parent.clone());
            }
        }
        out
    }

    fn finish_calls(&mut self) -> Vec<EventDraft> {
        self.classified.clear();
        self.open_shell.clear();
        self.hidden_calls.clear();
        for (id, represented) in self.wrappers.drain(..) {
            if represented {
                self.calls.remove(&id);
            }
        }
        let mut drafts: Vec<_> = self
            .calls
            .drain()
            .map(|(_, (id, mut data, ts))| {
                data["status"] = json!("interrupted");
                EventDraft::new(id, "tool_call", ts, data)
            })
            .collect();
        drafts.sort_by(|a, b| a.ts.cmp(&b.ts).then(a.id.cmp(&b.id)));
        drafts
    }

    fn event_msg(&mut self, p: &Value, ts: &str) -> Vec<EventDraft> {
        match p.get("type").and_then(|t| t.as_str()) {
            Some("thread_settings_applied") => {
                if let Some(settings) = p.get("thread_settings") {
                    self.model = s(settings, "model").or(self.model.take());
                    self.cwd = s(settings, "cwd").or(self.cwd.take());
                }
                vec![]
            }
            Some("thread_goal_updated") => {
                if let Some(draft) = super::goal_event(&p["goal"], ts) {
                    self.has_goal = true;
                    vec![draft]
                } else {
                    vec![]
                }
            }
            Some("thread_goal_cleared") if std::mem::take(&mut self.has_goal) => {
                vec![super::cleared_goal_event(ts)]
            }
            Some("warning") => p["message"]
                .as_str()
                .map(|text| {
                    EventDraft::new(
                        self.next_id("cx-warning-"),
                        "system",
                        ts,
                        json!({ "subtype": "warning", "text": text }),
                    )
                })
                .into_iter()
                .collect(),
            Some("stream_error") => {
                let id = self
                    .current_turn
                    .as_ref()
                    .map(|turn| format!("retry:{turn}"))
                    .unwrap_or_else(|| self.next_id("cx-retry-"));
                vec![EventDraft::new(
                    id,
                    "system",
                    ts,
                    json!({ "subtype": "retry", "text": s(p, "message").unwrap_or_default() }),
                )]
            }
            Some("task_started" | "turn_started") => {
                self.compacted_pending = false;
                self.last_ui_answer = None;
                self.current_turn = s(p, "turn_id");
                self.turn_from_log = self.current_turn.is_some();
                self.last_user = None;
                vec![]
            }
            Some("task_complete" | "turn_completed") => {
                self.last_user = None;
                self.turn_from_log = false;
                self.finish_calls()
            }
            Some("image_generation_end") => self.generated_image(p, ts),
            Some("realtime_item_completed") => {
                self.voice.item(&p["item"], true, ts).into_iter().collect()
            }
            Some(
                "turn_diff"
                | "model_rerouted"
                | "terminal_interaction"
                | "guardian_warning"
                | "auto_approval_review_started"
                | "auto_approval_review_completed"
                | "hook_started"
                | "hook_completed"
                | "mcp_tool_call_progress"
                | "thread_reverted"
                | "deprecation_notice",
            ) => super::desktop::history_notice(p, ts, self.current_turn.as_deref())
                .into_iter()
                .collect(),
            Some("item_completed") => {
                if matches!(
                    p.pointer("/item/type").and_then(Value::as_str),
                    Some("UserMessage" | "userMessage")
                ) && !self.turn_from_log
                {
                    if let Some(turn) = s(p, "turn_id") {
                        self.current_turn = Some(turn);
                        self.turn_from_log = true;
                    }
                }
                let item = &p["item"];
                let mut out = self.completed_item(item, ts);
                if !out.is_empty() {
                    let matching = self
                        .wrappers
                        .iter()
                        .position(|(id, _)| item["id"] == id.as_str());
                    let step = out.iter().any(|d| {
                        d.kind == "tool_call"
                            || d.kind == "file_change"
                            || d.data.get("imageItems").is_some()
                    });
                    let index =
                        matching.or_else(|| (step && self.wrappers.len() == 1).then_some(0));
                    if let Some(i) = index {
                        self.wrappers[i].1 = true;
                    }
                }
                for d in &mut out {
                    if d.turn_id.is_none() {
                        d.turn_id = s(p, "turn_id");
                    }
                }
                out
            }
            Some("user_message") => self.user_message(
                s(p, "message").unwrap_or_default(),
                vec![],
                0,
                UserRecord::Legacy,
                ts,
            ),
            // Legacy history mode writes started / interacted / interrupted this way (only
            // `completed` as an item); the spawn is then found by its task name.
            Some("sub_agent_activity") => {
                let mut item = p.clone();
                if s(&item, "kind").as_deref() == Some("started") {
                    let path = s(&item, "agent_path").unwrap_or_default();
                    let name = path.rsplit('/').next().unwrap_or("").to_string();
                    let call = self
                        .spawn_inputs
                        .iter()
                        .find(|(_, i)| s(i, "task_name").as_deref() == Some(name.as_str()))
                        .map(|(c, _)| c.clone());
                    item["id"] = json!(call);
                }
                self.subagent_activity(&item, ts)
            }
            Some("token_count") => {
                if self
                    .native_usage
                    .as_ref()
                    .is_some_and(|turn| Some(turn) == self.current_turn.as_ref())
                {
                    return vec![];
                }
                let Some(info) = p.get("info").filter(|i| !i.is_null()) else {
                    return vec![];
                };
                vec![Self::usage(
                    &info["last_token_usage"],
                    info.pointer("/total_token_usage/total_tokens"),
                    self.current_turn.clone(),
                    ts,
                )]
            }
            Some("turn_aborted") => {
                let id = self.next_id("cx-abort-");
                self.last_user = None;
                self.turn_from_log = false;
                let mut out = self.finish_calls();
                out.push(EventDraft::new(
                    id,
                    "status",
                    ts,
                    json!({ "state": "interrupted", "detail": s(p, "reason") }),
                ));
                out
            }
            Some("error") => {
                let id = self.next_id("cx-err-");
                vec![EventDraft::new(
                    id,
                    "error",
                    ts,
                    json!({ "message": s(p, "message").unwrap_or_default() }),
                )]
            }
            _ => vec![],
        }
    }
}

fn change_content_diff(path: &str, content: &Value, prefix: char) -> String {
    let text = content.as_str().unwrap_or_default();
    let lines = text.lines().count();
    let (old, new, ranges) = if prefix == '+' {
        (
            "/dev/null".to_string(),
            format!("b/{path}"),
            format!("-0,0 +1,{lines}"),
        )
    } else {
        (
            format!("a/{path}"),
            "/dev/null".to_string(),
            format!("-1,{lines} +0,0"),
        )
    };
    let mut diff = format!("--- {old}\n+++ {new}\n@@ {ranges} @@\n");
    for line in text.lines() {
        diff.push(prefix);
        diff.push_str(line);
        diff.push('\n');
    }
    diff
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_view_replays_as_one_tool_with_a_decoded_local_path() {
        let expected: crate::agents::model::AgentEvent = serde_json::from_str(include_str!(
            "../../../../../../protocol/fixtures/codex_image_view.json"
        ))
        .unwrap();
        let mut parser = CodexParser::new();
        let call = parser.feed(&json!({
            "type": "response_item", "payload": {
                "type": "function_call", "call_id": "look", "name": "view_image",
                "arguments": {"path": "C:/workspace/图 + 1.png"}
            }
        }));
        let viewed = parser.feed(&json!({
            "type": "event_msg", "payload": {"type": "item_completed", "turn_id": "turn-demo",
                "item": {"type": "ImageView", "id": "look", "path": "file:///C:/workspace/%E5%9B%BE%20%2B%201.png"}
            }
        }));
        assert_eq!(call[0].id, viewed[0].id);
        assert_eq!(viewed[0].id, expected.id);
        assert_eq!(viewed[0].kind, expected.kind);
        assert_eq!(viewed[0].turn_id, expected.turn_id);
        assert_eq!(viewed[0].data, expected.data);
        assert!(parser.feed(&json!({"type": "response_item", "payload": {
            "type": "function_call_output", "call_id": "look", "output": [{"type": "input_image"}]
        }})).is_empty());
    }

    #[test]
    fn desktop_rollout_keeps_turn_diffs_and_voice_separate() {
        let mut parser = CodexParser::new();
        for turn in ["a", "b"] {
            parser.feed(
                &json!({"type":"event_msg","payload":{"type":"task_started","turn_id":turn}}),
            );
            let changes=parser.feed(&json!({"type":"event_msg","payload":{"type":"turn_diff","unified_diff":"-before\n+after"}}));
            assert_eq!(changes[0].turn_id.as_deref(), Some(turn));
            assert_eq!(changes[0].id, format!("cx:turn/diff/updated:{turn}"));
            assert_eq!(changes[0].data["additions"], 1);
        }
        let voice=parser.feed(&json!({"type":"realtime_item","payload":{"id":"v","type":"frame","channels":{"voice_transcript":{"role":"user","text":"voice text"}}}}));
        assert_eq!(voice[0].data["voice"], true);
        assert_eq!(voice[0].kind, "user_message");
        let hidden=parser.feed(&json!({"type":"event_msg","payload":{"type":"item_completed","item":{"id":"answer","type":"AgentMessage","content":[{"text":"PRIVATE"}],"moderation":{"display":{"mode":"block"}}}}}));
        assert_eq!(hidden[0].data["hidden"], true);
        assert!(!hidden[0].data.to_string().contains("PRIVATE"));
    }

    #[test]
    fn codex_timeline_matches_the_shared_protocol_fixture() {
        use crate::agents::model::AgentEvent;

        let expected: Vec<AgentEvent> = serde_json::from_str(include_str!(
            "../../../../../../protocol/fixtures/codex_timeline.json"
        ))
        .unwrap();
        let mut parser = CodexParser::new();
        let mut project = |item: Value| {
            parser.feed(&json!({"timestamp":"2026-12-03T10:00:00Z","type":"event_msg","payload":{"type":"item_completed","turn_id":"turn-demo","item":item}}))
        };
        let user = project(json!({"type":"UserMessage","id":"u","content":[{"type":"local_image","path":"/workspace/example.png"}]})).remove(0);
        let change = project(json!({"type":"FileChange","id":"patch","status":"completed","changes":{"/workspace/readme.md":{"type":"update","unified_diff":"","move_path":"/workspace/example.md"}}})).remove(1);
        let answer = project(json!({"type":"AgentMessage","id":"answer","phase":"final_answer","content":[{"type":"Text","text":"Renamed the file."}]})).remove(0);
        let question = project(json!({"type":"AgentMessage","id":"ask","phase":"final_answer","content":[{"type":"Text","text":"Which file?\n- A\n- B"}],"questions":[{"title":"Which file?","options":["A","B"]}]})).remove(0);
        let search = project(
            json!({"type":"Extension","kind":"web.search","id":"search","action":{"queries":["Example"]},"results":[
                {"title":"Example","url":"https://example.com/docs","snippet":"private"},
                {"url":"https://example.com/docs"},{"url":"file:///private"},{"url":"https://example.com/?token=private"}
            ]}),
        );
        let rows: Vec<_> = [user, change, answer, question]
            .into_iter()
            .chain(search)
            .collect();
        assert_eq!(rows.len(), expected.len());
        for (parsed, expected) in rows.iter().zip(expected) {
            assert_eq!(parsed.id, expected.id);
            assert_eq!(parsed.kind, expected.kind);
            assert_eq!(parsed.turn_id, expected.turn_id);
            for (key, value) in expected.data.as_object().unwrap() {
                assert_eq!(&parsed.data[key], value, "{key}");
            }
        }
    }

    #[test]
    fn paginated_rollout_merges_duplicate_records_and_keeps_images_and_repeated_prompts() {
        use crate::agents::store::SessionLog;

        let mut parser = CodexParser::new();
        let mut log = SessionLog::new("codex:thread", None);
        let png = "data:image/png;base64,iVBORw0KGgo=";
        let started = |turn: &str| json!({"type":"event_msg","payload":{"type":"task_started","turn_id":turn}});
        let response = |text: &str| json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":text}]}});
        let completed = |turn: &str, item: Value| json!({"type":"event_msg","payload":{"type":"item_completed","turn_id":turn,"item":item}});
        let mut feed = |record: Value| {
            for draft in parser.feed(&record) {
                log.upsert(draft, false);
            }
        };
        for turn in ["t1", "t2"] {
            feed(started(turn));
            feed(response("Look"));
            feed(completed(
                turn,
                json!({"type":"UserMessage","id":format!("u-{turn}"),"content":[
                    {"type":"text","text":"Look"}, {"type":"image","image_url":png}
                ]}),
            ));
        }
        feed(response("Look"));
        feed(completed(
            "t2",
            json!({"type":"UserMessage","id":"steer","content":[
                {"type":"text","text":"Look"}, {"type":"local_image","path":"/workspace/example.png"}
            ]}),
        ));
        feed(completed(
            "t2",
            json!({"type":"UserMessage","id":"image-only","content":[
                {"type":"local_image","path":"/workspace/another.png"}
            ]}),
        ));
        let answer = json!({"type":"AgentMessage","id":"a1","phase":"final_answer","content":[{"type":"Text","text":"Done"}]});
        feed(completed("t2", answer.clone()));
        let mut answer = answer;
        answer["type"] = json!("message");
        answer["role"] = json!("assistant");
        feed(json!({"type":"response_item","payload":answer}));
        let users: Vec<_> = log.iter().filter(|e| e.kind == "user_message").collect();
        assert_eq!(users.len(), 4);
        assert_eq!(users[0].turn_id.as_deref(), Some("t1"));
        assert_eq!(users[1].turn_id.as_deref(), Some("t2"));
        assert_eq!(users[0].data["imageItems"][0]["url"], png);
        assert_eq!(
            users[2].data["imageItems"][0]["path"],
            "/workspace/example.png"
        );
        assert_eq!(users[3].data["text"], "");
        assert_eq!(users[3].data["images"], 1);
        let answers: Vec<_> = log
            .iter()
            .filter(|e| e.kind == "assistant_message")
            .collect();
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].data["phase"], "final_answer");
    }

    #[test]
    fn paginated_rollout_replays_structured_steps_and_native_turn_usage() {
        use crate::agents::store::SessionLog;

        let mut parser = CodexParser::new();
        let mut log = SessionLog::new("codex:thread", None);
        let item = |item: Value| json!({"type":"event_msg","payload":{"type":"item_completed","turn_id":"t","item":item}});
        let records = [
            json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"t"}}),
            item(json!({"type":"Plan","id":"plan","text":"1. Inspect the source"})),
            item(
                json!({"type":"CommandExecution","id":"cmd","command":["echo","test"],"cwd":"/workspace","status":"completed","aggregated_output":"test","exit_code":0}),
            ),
            item(
                json!({"type":"FileChange","id":"diff","changes":{"readme.md":{"type":"add","content":"test\n"}},"status":"completed"}),
            ),
            json!({"type":"response_item","payload":{"type":"function_call","call_id":"tool","name":"mcp__example__test","arguments":"{}"}}),
            item(
                json!({"type":"McpToolCall","id":"tool","server":"example","tool":"test","arguments":{"apiKey":"synthetic-secret-1234"},"status":"completed","result":{"isError":true,"content":[{"type":"text","text":"Failure"}]}}),
            ),
            json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"tool","output":"Failure"}}),
            item(json!({"type":"Extension","id":"web","kind":"web.search","query":"example"})),
            item(
                json!({"type":"ExitedReviewMode","id":"review","review_output":{"overall_explanation":"Needs a fix","findings":[{"title":"Check input","body":"Handle empty input"}]}}),
            ),
            json!({"type":"token_usage_record","payload":{"turn_id":"t","turn_token_usage":{"input_tokens":30,"output_tokens":9,"cached_input_tokens":4,"cache_write_input_tokens":2},"thread_token_usage":{"total_tokens":99}}}),
            json!({"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":2}}}}),
        ];
        for record in records {
            for draft in parser.feed(&record) {
                log.upsert(draft, false);
            }
        }
        assert_eq!(log.get("cx-item-plan").unwrap().data["proposedPlan"], true);
        assert_eq!(log.get("cx-res-cmd").unwrap().data["text"], "test");
        assert_eq!(log.get("fc:diff:0").unwrap().data["additions"], 1);
        assert_eq!(log.get("cx-res-tool").unwrap().data["isError"], true);
        assert_eq!(
            log.get("cx-tc-tool").unwrap().data["input"]["apiKey"]["redacted"],
            true
        );
        assert_eq!(log.get("cx-w-web").unwrap().data["title"], "example");
        assert!(log.get("cx-item-review").unwrap().data["text"]
            .as_str()
            .unwrap()
            .contains("Handle empty input"));
        assert_eq!(log.get("cx-usage-t").unwrap().data["inputTokens"], 30);
        assert_eq!(log.get("cx-usage-t").unwrap().data["cacheWriteTokens"], 2);
        assert!(log.iter().all(|e| e.turn_id.as_deref() == Some("t")));
    }

    /// Shapes taken from real Codex / Codex Desktop rollouts (texts shortened).
    #[test]
    fn assistant_rollout_drops_the_internal_memory_footer() {
        let mut parser = CodexParser::new();
        let footer = "<oai-mem-citation>\n<citation_entries>\nMEMORY.md:1-2\n</citation_entries>\n<rollout_ids>\n</rollout_ids>\n</oai-mem-citation>";
        let response = |text: String| {
            json!({
                "type":"response_item",
                "payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}
            })
        };
        let events = parser.feed(&response(format!("Answer\n\n{footer}")));
        assert_eq!(events[0].data["text"], "Answer");

        let example = format!("```xml\n{footer}\n```");
        let events = parser.feed(&response(example.clone()));
        assert_eq!(events[0].data["text"], example);
    }

    #[test]
    fn injected_context_is_not_a_user_message() {
        for t in [
            "<environment_context>\n  <cwd>D:\\p</cwd>\n</environment_context>",
            "<external_codex_apps_open_page>{\"page_id\":null}</external_codex_apps_open_page>",
            "<send_user_message_question_reply>\n[{\"questionItemId\":\"x\"}]\n</send_user_message_question_reply>",
            "<recommended_plugins>\nHere is a list of plugins\n</recommended_plugins>",
            "<turn_aborted>\nThe user interrupted the previous turn on purpose.\n</turn_aborted>",
            "<heartbeat>\r\n  <automation_id>a</automation_id>\r\n</heartbeat>",
            "<codex_internal_context kind=\"x\">y</codex_internal_context>",
            "# AGENTS.md instructions for D:\\p\n\n<INSTRUCTIONS>\nx\n</INSTRUCTIONS>",
            "<image>",
            "</image>",
            "<image name=[Image #1] path=\"C:/a.png\">",
        ] {
            assert!(user_display_text(t).is_none(), "{t}");
        }
        // What people type stays, markup included.
        for t in [
            "<b>bold</b> please",
            "<div>",
            "# Plan\nstep one",
            "fix <some_tag> handling",
        ] {
            assert_eq!(user_display_text(t).as_deref(), Some(t), "{t}");
        }
    }

    #[test]
    fn desktop_context_around_the_request_is_dropped() {
        let files = "\n# Files mentioned by the user:\n\n## shot.png: C:/Users/u/shot.png\n\n## My request for Codex:\nmake the UI\n";
        assert_eq!(
            user_display_text(files).as_deref(),
            Some("make the UI\n\nC:/Users/u/shot.png")
        );
        let browser = "\n<in-app-browser-context source=\"ambient-ui-state\">\nThis block is automatically supplied\n</in-app-browser-context>\n\n## My request for Codex:\nwhy is postchat slow\n";
        assert_eq!(
            user_display_text(browser).as_deref(),
            Some("why is postchat slow")
        );
    }

    #[test]
    fn parses_basic_rollout() {
        let mut p = CodexParser::new();
        let lines = vec![
            json!({"timestamp":"2026-11-14T00:00:00Z","type":"session_meta","payload":{"id":"th1","cwd":"/p","originator":"codex_cli_rs","cli_version":"0.137.0","git":{"branch":"main"}}}),
            json!({"timestamp":"2026-11-14T00:00:00Z","type":"turn_context","payload":{"model":"gpt-x","cwd":"/p"}}),
            json!({"timestamp":"2026-11-14T00:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>x</environment_context>"}]}}),
            json!({"timestamp":"2026-11-14T00:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"list files"}]}}),
            json!({"timestamp":"2026-11-14T00:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"list files"}}),
            json!({"timestamp":"2026-11-14T00:00:02Z","type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{\"command\":[\"ls\"]}","call_id":"c1"}}),
            json!({"timestamp":"2026-11-14T00:00:03Z","type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"{\"output\":\"a\\nb\",\"metadata\":{\"exit_code\":0}}"}}),
            json!({"timestamp":"2026-11-14T00:00:04Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Two files."}]}}),
            json!({"timestamp":"2026-11-14T00:00:04Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":5,"output_tokens":2},"total_token_usage":{"total_tokens":7}}}}),
        ];
        let ev: Vec<_> = lines.iter().flat_map(|l| p.feed(l)).collect();
        let kinds: Vec<_> = ev.iter().map(|e| e.kind).collect();
        assert_eq!(
            kinds,
            vec![
                "user_message",
                "tool_call",
                "tool_call",
                "tool_result",
                "assistant_message",
                "usage"
            ]
        );
        assert_eq!(ev[1].data["title"], "ls");
        assert_eq!(ev[2].data["status"], "completed");
        assert_eq!(ev[3].data["text"], "a\nb");
        assert_eq!(ev[3].data["exitCode"], 0);
        assert_eq!(p.thread_id.as_deref(), Some("th1"));
        assert_eq!(p.model.as_deref(), Some("gpt-x"));
        assert_eq!(p.git_branch.as_deref(), Some("main"));
        assert_eq!(p.title.as_deref(), Some("list files"));
    }

    #[test]
    fn apply_patch_diffs() {
        let patch = "*** Begin Patch\n*** Update File: src/a.rs\n@@\n-old\n+new\n*** Add File: b.txt\n+hello\n*** End Patch";
        let d = apply_patch_to_diffs(patch);
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].0, "src/a.rs");
        assert_eq!(d[0].1, None);
        assert_eq!(d[0].2, "modify");
        assert!(d[0].3.contains("-old\n+new"));
        assert_eq!(d[1].2, "add");
        let rename_patch = "*** Begin Patch\n*** Update File: src/old.rs\n*** Move to: src/new.rs\n@@\n-a\n+b\n*** End Patch";
        let renamed = apply_patch_to_diffs(rename_patch);
        assert_eq!(renamed.len(), 1);
        assert_eq!(renamed[0].0, "src/new.rs");
        assert_eq!(renamed[0].1.as_deref(), Some("src/old.rs"));
        assert_eq!(renamed[0].2, "rename");
        let mut p = CodexParser::new();
        let ev = p.feed(&json!({"type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","call_id":"c9","input":patch}}));
        assert_eq!(ev.iter().filter(|e| e.kind == "file_change").count(), 2);
        let rename_ev = p.feed(&json!({"type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","call_id":"c10","input":rename_patch}}));
        let fc = rename_ev.iter().find(|e| e.kind == "file_change").unwrap();
        assert_eq!(fc.data["change"], "rename");
        assert_eq!(fc.data["path"], "src/new.rs");
        assert_eq!(fc.data["oldPath"], "src/old.rs");
    }

    #[test]
    fn generated_images_replay_as_gallery_messages() {
        let mut parser = CodexParser::new();
        let image = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jCuoAAAAASUVORK5CYII=";
        let legacy = parser.feed(&json!({
            "type": "event_msg", "payload": {
                "type": "image_generation_end", "call_id": "image-call", "status": "completed",
                "revised_prompt": "A single pixel", "result": image, "saved_path": "/repo/generated.png"
            }
        }));
        let extension = parser.feed(&json!({
            "type": "event_msg", "payload": {
                "type": "item_completed", "item": {
                    "type": "Extension", "kind": "image_gen.generation", "id": "image-call",
                    "status": "completed", "revisedPrompt": "A single pixel", "image": {"result": image},
                    "savedPath": "/repo/generated.png"
                }
            }
        }));
        assert_eq!(legacy[0].id, extension[0].id);
        assert_eq!(legacy[0].kind, "assistant_message");
        assert_eq!(legacy[0].data, extension[0].data);
        assert_eq!(legacy[0].data["text"], "A single pixel");
        assert_eq!(
            legacy[0].data["imageItems"][0],
            json!({"kind": "base64", "data": image, "path": "/repo/generated.png"})
        );
    }

    #[test]
    fn plan_and_errors() {
        let mut p = CodexParser::new();
        p.feed(&json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"t1"}}));
        let ev1 = p.feed(&json!({"type":"response_item","payload":{"type":"function_call","name":"update_plan","call_id":"p1","arguments":"{\"explanation\":\"First pass\",\"plan\":[{\"step\":\"a\",\"status\":\"in_progress\"}]}"}}));
        let plan1 = ev1.iter().find(|e| e.kind == "plan").unwrap();
        assert_eq!(plan1.data["explanation"], "First pass");
        let ev2 = p.feed(&json!({"type":"response_item","payload":{"type":"function_call","name":"update_plan","call_id":"p2","arguments":"{\"explanation\":\"Done\",\"plan\":[{\"step\":\"a\",\"status\":\"completed\"}]}"}}));
        let plan2 = ev2.iter().find(|e| e.kind == "plan").unwrap();
        // Repeated plan updates in the same turn overwrite the same plan id.
        assert_eq!(plan1.id, plan2.id);
        assert_eq!(plan2.data["explanation"], "Done");
        let ev = p.feed(&json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"p1","output":{"content":"bad","success":false}}}));
        assert_eq!(ev[0].data["status"], "failed");
        let goal_ev = p.feed(&json!({"type":"event_msg","payload":{"type":"thread_goal_updated","goal":{"objective":"Ship beta","status":"active","tokenBudget":10000,"tokensUsed":2500}}}));
        assert_eq!(goal_ev.len(), 1);
        assert_eq!(goal_ev[0].id, crate::agents::codex::GOAL_ID);
        assert_eq!(goal_ev[0].data["goal"]["objective"], "Ship beta");
        let clear_ev =
            p.feed(&json!({"type":"event_msg","payload":{"type":"thread_goal_cleared"}}));
        assert_eq!(clear_ev.len(), 1);
        assert!(clear_ev[0].data["goal"].is_null());
        assert!(p.feed(&json!({"type":"weird"})).is_empty());
    }
    #[test]
    fn spawn_and_wait_preserve_the_subagent_group() {
        let mut p = CodexParser::new();
        p.feed(&json!({"type":"response_item","payload":{"type":"function_call","name":"spawn_agent","call_id":"spawn","arguments":"{\"message\":\"Review login\",\"agent_type\":\"explorer\"}"}}));
        let events = p.feed(&json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"spawn","output":"{\"agent_id\":\"child\"}"}}));
        let child = events.iter().find(|e| e.kind == "subagent").unwrap();
        assert_eq!(child.parent_id.as_deref(), Some("cx-tc-spawn"));
        assert_eq!(child.data["description"], "Review login");
        p.feed(&json!({"type":"response_item","payload":{"type":"function_call","name":"wait","call_id":"wait","arguments":"{}"}}));
        let events = p.feed(&json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"wait","output":{"status":{"child":{"completed":"done"}}}}}));
        let child = events.iter().find(|e| e.kind == "subagent").unwrap();
        assert_eq!(child.parent_id.as_deref(), Some("cx-tc-spawn"));
        assert_eq!(child.data["status"], "completed");
    }

    const ENC: &str = "gAAAAABrAGpqUv7yFlFVw8nHPlAfcPGKAEpCvqOnIk8ELpTTGqTtlMIrcFDsQQx0hoAv65Yy";

    fn mail(author: &str, recipient: &str, kind: &str, payload: Option<&str>) -> Value {
        let mut content = vec![json!({"type":"input_text","text":
            format!("Message Type: {kind}\nTask name: {recipient}\nSender: {author}\nPayload:\n{}", payload.unwrap_or(""))})];
        if payload.is_none() {
            content.push(json!({"type":"encrypted_content","encrypted_content":ENC}));
        }
        json!({"type":"response_item","payload":{"type":"agent_message","author":author,"recipient":recipient,"content":content}})
    }

    /// Multi-agent v2 as written by Codex 0.137 (Desktop): `spawn_agent {task_name, message}`
    /// answers with the path only; `SubAgentActivity` items carry the child's thread id.
    #[test]
    fn multi_agent_v2_children_in_the_parent_rollout() {
        let mut p = CodexParser::new();
        p.feed(&json!({"type":"session_meta","payload":{"id":"root-th","source":"vscode","agent_path":null}}));
        p.feed(
            &json!({"type":"event_msg","payload":{"type":"user_message","message":"analyse it"}}),
        );
        let call = p.feed(&json!({"type":"response_item","payload":{"type":"function_call","name":"spawn_agent","namespace":"collaboration",
            "call_id":"c1","arguments":format!("{{\"task_name\":\"evidence\",\"message\":\"{ENC}\"}}")}}));
        assert_eq!(
            call[0].data["title"], "evidence",
            "an encrypted message is never the title"
        );
        let started = p.feed(&json!({"type":"event_msg","payload":{"type":"item_completed","thread_id":"root-th",
            "item":{"type":"SubAgentActivity","model":"gpt-x","id":"c1","kind":"started","agent_thread_id":"child-th","agent_path":"/root/evidence"}}}));
        assert_eq!(started.len(), 1);
        let row = &started[0];
        assert_eq!(row.id, "cx-sa-child-th");
        assert_eq!(row.kind, "subagent");
        assert_eq!(row.parent_id.as_deref(), Some("cx-tc-c1"));
        assert_eq!(row.data["agentId"], "child-th");
        assert_eq!(row.data["description"], "evidence");
        assert_eq!(row.data["status"], "running");
        assert_eq!(row.data["model"], "gpt-x");
        assert_eq!(row.turn_id.as_deref(), Some("cx-u-1"));

        // The output names the path only and adds no second row.
        let out = p.feed(&json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"{\"task_name\":\"/root/evidence\"}"}}));
        assert!(out.iter().all(|e| e.kind != "subagent"));
        assert_eq!(
            out.iter().find(|e| e.kind == "tool_call").unwrap().data["status"],
            "completed"
        );

        // Progress mail with an encrypted payload changes nothing visible.
        let m = p.feed(&mail("/root/evidence", "/root", "MESSAGE", None));
        assert!(m[0].data.get("summary").is_none());
        p.feed(&json!({"type":"event_msg","payload":{"type":"user_message","message":"next question"}}));
        let done = p.feed(&json!({"type":"event_msg","payload":{"type":"item_completed",
            "item":{"type":"SubAgentActivity","id":"subagent-completed-x","kind":"completed","agent_thread_id":"child-th","agent_path":"/root/evidence"}}}));
        assert_eq!(done[0].id, "cx-sa-child-th");
        assert_eq!(done[0].data["status"], "completed");
        assert_eq!(
            done[0].turn_id.as_deref(),
            Some("cx-u-1"),
            "stays in the turn that spawned it"
        );
        let ans = p.feed(&mail(
            "/root/evidence",
            "/root",
            "FINAL_ANSWER",
            Some("Found three facts.\nMore detail."),
        ));
        assert_eq!(ans.len(), 1);
        assert_eq!(ans[0].id, "cx-sa-child-th");
        assert_eq!(ans[0].data["result"], "Found three facts.\nMore detail.");
        assert_eq!(ans[0].data["summary"], "Found three facts.");
        assert_eq!(ans[0].parent_id.as_deref(), Some("cx-tc-c1"));
        // Mail this thread sends is not shown again.
        assert!(p
            .feed(&mail("/root", "/root/evidence", "MESSAGE", Some("hi")))
            .is_empty());
    }

    /// Legacy history mode (`event_msg/sub_agent_activity`) and an error reported as a final answer.
    #[test]
    fn legacy_activity_and_errored_final_answer() {
        let mut p = CodexParser::new();
        p.feed(&json!({"type":"session_meta","payload":{"id":"root-th"}}));
        p.feed(
            &json!({"type":"response_item","payload":{"type":"function_call","name":"spawn_agent",
            "call_id":"c7","arguments":"{\"task_name\":\"lint\",\"message\":\"Run the linter\"}"}}),
        );
        let st = p.feed(
            &json!({"type":"event_msg","payload":{"type":"sub_agent_activity","event_id":"e1",
            "kind":"started","agent_thread_id":"th-l","agent_path":"/root/lint"}}),
        );
        assert_eq!(st[0].id, "cx-sa-th-l");
        assert_eq!(st[0].parent_id.as_deref(), Some("cx-tc-c7"));
        assert_eq!(st[0].data["description"], "Run the linter");
        let end = p.feed(&mail(
            "/root/lint",
            "/root",
            "FINAL_ANSWER",
            Some("Agent errored: tool crashed"),
        ));
        assert_eq!(end[0].data["status"], "failed");
    }

    /// A v2 child's rollout is a fork: its own `session_meta`, then the parent's, then the
    /// parent's history, then the child's records from `thread_settings_applied` on.
    #[test]
    fn child_rollout_skips_the_inherited_parent_history() {
        let mut p = CodexParser::new();
        let lines = vec![
            json!({"type":"session_meta","payload":{"id":"child-th","forked_from_id":"root-th","agent_path":"/root/evidence",
                "source":{"subagent":{"thread_spawn":{"parent_thread_id":"root-th","depth":1,"agent_path":"/root/evidence"}}}}}),
            json!({"type":"session_meta","payload":{"id":"root-th","source":"vscode","cwd":"/elsewhere"}}),
            json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"parent prompt"}]}}),
            json!({"type":"response_item","payload":{"type":"function_call","name":"exec","call_id":"old","arguments":"{}"}}),
            json!({"type":"event_msg","payload":{"type":"thread_settings_applied","thread_id":"root-th"}}),
            json!({"type":"event_msg","payload":{"type":"turn_aborted","reason":"interrupted"}}),
            json!({"type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"You are now a newly spawned child agent."}]}}),
            json!({"type":"event_msg","payload":{"type":"thread_settings_applied","thread_id":"child-th"}}),
            mail(
                "/root",
                "/root/evidence",
                "NEW_TASK",
                Some("Collect the evidence"),
            ),
            json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"On it."}]}}),
            // The child mailed its parent: not a sub-agent of this thread.
            json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"SubAgentActivity","id":"c9",
                "kind":"interacted","agent_thread_id":"root-th","agent_path":"/root"}}}),
        ];
        let ev: Vec<_> = lines.iter().flat_map(|l| p.feed(l)).collect();
        let kinds: Vec<_> = ev.iter().map(|e| e.kind).collect();
        assert_eq!(kinds, vec!["user_message", "assistant_message"]);
        assert_eq!(ev[0].data["text"], "Collect the evidence");
        assert_eq!(ev[0].data["from"], "/root");
        assert_eq!(p.thread_id.as_deref(), Some("child-th"));
        assert_eq!(p.title.as_deref(), Some("Collect the evidence"));

        // A child without its own text (encrypted task) gets a short note instead.
        let mut q = CodexParser::new();
        q.feed(&json!({"type":"session_meta","payload":{"id":"c2","agent_path":"/root/x"}}));
        let n = q.feed(&mail("/root", "/root/x", "NEW_TASK", None));
        assert_eq!(n[0].kind, "system");
    }

    /// Rollout shell calls that only read files are `read` steps with openable files, like
    /// Claude Code's Read; a code-mode `exec` shows the commands it runs and takes Codex's
    /// `CommandExecution` parse; an `apply_patch` names its files.
    #[test]
    fn code_mode_keeps_individual_steps_and_skips_only_represented_wrappers() {
        let mut p = CodexParser::new();
        let mut log = crate::agents::store::SessionLog::new("codex:demo", None);
        let ui = |item: Value| json!({"type":"event_msg","payload":{"type":"item_completed","turn_id":"t","item":item}});
        let wrap = |id: &str| json!({"type":"response_item","payload":{"type":"custom_tool_call","name":"exec","input":"script","call_id":id}});
        let output = |id: &str| json!({"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":id,"output":[{"type":"input_text","text":"plain text"},{"type":"input_image","image_url":"data:image/png;base64,HIDDEN"}]}});
        for r in [
            json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"t"}}),
            wrap("x"),
            ui(
                json!({"type":"CommandExecution","command":["echo","one"],"id":"first","status":"completed","exit_code":0,"aggregated_output":"one"}),
            ),
            ui(
                json!({"type":"CommandExecution","command":["echo","two"],"id":"second","status":"failed","exit_code":2,"aggregated_output":"two"}),
            ),
            output("x"),
            wrap("fallback"),
            output("fallback"),
            json!({"type":"compacted","payload":{}}),
            ui(json!({"type":"ContextCompaction","id":"c"})),
            ui(json!({"type":"Reasoning","id":"r","summary_text":["Summary"]})),
            json!({"type":"response_item","payload":{"type":"reasoning","id":"r","summary":[{"text":"Summary"}]}}),
            json!({"type":"response_item","payload":{"type":"function_call","name":"request_user_input_async","arguments":"{}","call_id":"q"}}),
            ui(
                json!({"type":"AgentMessage","id":"q","content":[{"text":"Choice?"}],"questions":[{"title":"Choice?"}]}),
            ),
            json!({"type":"response_item","payload":{"type":"message","role":"assistant","id":"q","content":[{"text":"Choice?"}]}}),
            output("q"),
            ui(
                json!({"type":"UserMessage","id":"reply","content":[{"type":"text","text":r#"<send_user_message_question_reply>[{"questionItemId":"[\"request_user_input_async\",\"q\",0]","answer":"Option 1"}]</send_user_message_question_reply>"#}]}),
            ),
            wrap("aborted"),
            json!({"type":"event_msg","payload":{"type":"turn_aborted"}}),
        ] {
            for d in p.feed(&r) {
                log.upsert(d, false);
            }
        }
        assert_eq!(
            log.get("cx-a-q").unwrap().data["questions"][0]["title"],
            "Choice?"
        );
        assert_eq!(log.get("cx-res-first").unwrap().data["text"], "one");
        assert_eq!(log.get("cx-res-second").unwrap().data["exitCode"], 2);
        assert_eq!(log.get("cx-tc-second").unwrap().data["status"], "failed");
        assert!(log.get("cx-tc-x").is_none() && log.get("cx-tc-q").is_none());
        assert_eq!(
            log.get("cx-res-fallback").unwrap().data["text"],
            "plain text"
        );
        assert_eq!(
            log.get("cx-tc-aborted").unwrap().data["status"],
            "interrupted"
        );
        assert_eq!(log.iter().filter(|e| e.kind == "reasoning").count(), 1);
        assert_eq!(
            log.iter()
                .filter(|e| e.data["subtype"] == "compacted")
                .count(),
            1
        );
        assert_eq!(
            log.iter().find(|e| e.kind == "user_message").unwrap().data["text"],
            "Option 1"
        );
        assert!(log.iter().all(|e| !e.data.to_string().contains("HIDDEN")));
    }

    #[test]
    fn reads_and_edits_like_claude_code() {
        let mut p = CodexParser::new();
        p.feed(&json!({"type":"session_meta","payload":{"id":"th","cwd":"/repo"}}));
        let ev = p.feed(&json!({"type":"response_item","payload":{"type":"function_call","name":"exec_command",
            "call_id":"r1","arguments":"{\"cmd\":\"sed -n '1,40p' src/main.rs\",\"workdir\":\"/repo\"}"}}));
        assert_eq!(ev[0].data["category"], "read");
        assert_eq!(ev[0].data["title"], "/repo/src/main.rs");
        assert_eq!(
            ev[0].data["files"],
            json!([{ "path": "/repo/src/main.rs", "offset": 1, "limit": 40 }])
        );
        let out = p.feed(&json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"r1","output":"fn main() {}"}}));
        let tc = out.iter().find(|e| e.kind == "tool_call").unwrap();
        assert_eq!(tc.data["category"], "read");
        assert_eq!(tc.data["status"], "completed");

        let ev = p.feed(
            &json!({"type":"response_item","payload":{"type":"function_call","name":"shell",
            "call_id":"r2","arguments":"{\"command\":[\"bash\",\"-lc\",\"rg -n todo src\"]}"}}),
        );
        assert_eq!(ev[0].data["category"], "search");
        let ev = p.feed(
            &json!({"type":"response_item","payload":{"type":"function_call","name":"shell",
            "call_id":"r3","arguments":"{\"command\":[\"bash\",\"-lc\",\"cargo test\"]}"}}),
        );
        assert_eq!(ev[0].data["category"], "shell");
        assert!(ev[0].data.get("files").is_none());

        // Code mode: the script's command, then Codex's parse of what ran.
        let script = "text(await tools.exec_command({cmd:\"python x.py\"}))";
        let ev = p.feed(&json!({"type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"x1","input":script}}));
        assert_eq!(ev[0].data["category"], "shell");
        assert_eq!(ev[0].data["title"], "python x.py");
        assert_eq!(ev[0].data["input"]["command"], "python x.py");
        let script = "text(await tools.exec_command({cmd:\"Get-Content -LiteralPath README.md\"}))";
        p.feed(&json!({"type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"x2","input":script}}));
        let up = p.feed(&json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"CommandExecution","id":"exec-1",
            "command":["pwsh.exe","-Command","Get-Content -LiteralPath README.md"],"cwd":"file:///C:/proj",
            "parsed_cmd":[{"type":"read","cmd":"Get-Content -LiteralPath README.md","name":"README.md","path":"C:/proj/README.md"}]}}}));
        assert_eq!(up.len(), 1);
        assert_eq!(up[0].id, "cx-tc-x2");
        assert_eq!(up[0].data["category"], "read");
        assert!(up[0].data["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["path"] == "C:/proj/README.md"));

        // An idle wait shows nothing, neither the call nor its output.
        assert!(p
            .feed(&json!({"type":"response_item","payload":{"type":"function_call","name":"sleep","call_id":"z","arguments":"{\"seconds\":5}"}}))
            .is_empty());
        assert!(p
            .feed(&json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"z","output":"slept"}}))
            .is_empty());

        let patch = "*** Begin Patch\n*** Update File: src/a.rs\n@@\n-old\n+new\n*** End Patch";
        let ev = p.feed(&json!({"type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","call_id":"e1","input":patch}}));
        assert_eq!(ev[0].data["title"], "src/a.rs");
        assert_eq!(ev[0].data["files"], json!([{ "path": "/repo/src/a.rs" }]));
        assert_eq!(ev[0].data["category"], "edit");
    }
}

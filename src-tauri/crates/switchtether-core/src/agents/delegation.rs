//! Delegation: from inside one session the user hands a task to another agent
//! (docs/PROTOCOL.md §7.16).
//!
//! `@Codex review this turn` on the phone starts an ordinary managed session of the chosen agent
//! (model, effort and permission mode as chosen) in the same folder. Its first message is the task,
//! followed by a marked line naming the session it came from and the context files SwitchTether
//! wrote for it (the recent conversation, the last turn's changes, the uncommitted changes) under
//! its own attachments directory — never into the project. The child is a normal conversation:
//! the phone can open it, answer its approvals and keep talking to it.
//!
//! The session the task came from (the parent) shows a `delegation` row (id `dlg:<id>`) that
//! follows the child: starting → running / waiting → completed / failed / interrupted, with the
//! child's final answer as `result`. "Return" sends that answer to the parent's agent as a user
//! message with a marked header, so it stays in the parent's own transcript. The rows themselves
//! are not part of any agent transcript: they are kept in `<data dir>/delegations.json` and laid
//! back into the parent's timeline whenever its log is (re)built.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::attachments::{self, Attachment};
use super::model::{DelegatedFrom, EventDraft, Liveness};
use super::store::SessionLog;
use super::{AgentHub, CreateSession};
use crate::error::{ApiError, ApiResult};

/// Start of the line the child's first message carries after the task.
pub const TASK_PREFIX: &str = "[SwitchTether delegated task ";
/// First line of the message that returns a result to the parent.
pub const RESULT_PREFIX: &str = "[SwitchTether delegation result ";
pub const MAX_TASK_CHARS: usize = 20_000;
/// The child's answer kept on the row and passed back (the child's own transcript keeps it all).
pub const MAX_RESULT_BYTES: usize = 64 * 1024;
/// Delegated tasks running at the same time on one desktop.
pub const MAX_RUNNING: usize = 4;
pub const MAX_RECENT_TURNS: u32 = 10;
const MAX_RECORDS: usize = 300;
const MAX_CONTEXT_FILE_BYTES: usize = 512 * 1024;
const WATCH_INTERVAL: Duration = Duration::from_secs(2);
pub const AGENTS: &[&str] = &["claude_code", "codex", "opencode", "agy", "dsh"];

pub fn agent_label(agent: &str) -> &str {
    match agent {
        "claude_code" => "Claude Code",
        "codex" => "Codex",
        "opencode" => "OpenCode",
        "agy" => "Antigravity",
        "dsh" => "DeepSeek Harness",
        other => other,
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextRequest {
    /// The parent's last N turns (0..=10) as `conversation.md`.
    #[serde(default)]
    pub recent_turns: u32,
    /// The files the parent's last turn changed, as `turn.diff`.
    #[serde(default)]
    pub turn_diff: bool,
    /// The repository's uncommitted changes (`git diff` + `git diff --cached`) as `uncommitted.diff`.
    #[serde(default)]
    pub uncommitted: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DelegateRequest {
    pub agent: String,
    pub task: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub permission_mode: Option<String>,
    #[serde(default)]
    pub context: ContextRequest,
    /// Attachments uploaded for the parent session (`POST /v1/sessions/{parent}/attachments`).
    #[serde(default)]
    pub attachments: Vec<String>,
    /// `manual` (default): the phone returns the answer; `auto`: returned when the child finishes.
    #[serde(default)]
    pub return_mode: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Delegation {
    pub id: String,
    pub parent_session_id: String,
    pub child_session_id: String,
    pub agent: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub permission_mode: Option<String>,
    pub task: String,
    /// Names of the context files handed to the child (`conversation.md`, `turn.diff`, …).
    #[serde(default)]
    pub context: Vec<String>,
    pub return_mode: String,
    /// `starting`, `running`, `waiting`, `completed`, `failed`, `interrupted`.
    pub status: String,
    #[serde(default)]
    pub result: Option<String>,
    #[serde(default)]
    pub result_truncated: bool,
    #[serde(default)]
    pub error: Option<String>,
    pub created_at_ms: i64,
    #[serde(default)]
    pub finished_at_ms: Option<i64>,
    #[serde(default)]
    pub returned_at_ms: Option<i64>,
    #[serde(default)]
    pub return_error: Option<String>,
    /// The child was seen working (busy or waiting) at least once.
    #[serde(default)]
    pub seen_busy: bool,
}

pub fn is_terminal(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "interrupted")
}

impl Delegation {
    /// The `DelegationView` the phone receives (also the `delegation` event's data).
    pub fn view(&self) -> Value {
        json!({
            "delegationId": self.id,
            "parentSessionId": self.parent_session_id,
            "childSessionId": self.child_session_id,
            "agent": self.agent,
            "model": self.model,
            "effort": self.effort,
            "permissionMode": self.permission_mode,
            "task": self.task,
            "context": self.context,
            "returnMode": self.return_mode,
            "status": self.status,
            "result": self.result,
            "resultTruncated": self.result_truncated,
            "error": self.error,
            "createdAtMs": self.created_at_ms,
            "finishedAtMs": self.finished_at_ms,
            "returnedAtMs": self.returned_at_ms,
            "returnError": self.return_error,
        })
    }

    pub fn event(&self) -> EventDraft {
        EventDraft::new(
            format!("dlg:{}", self.id),
            "delegation",
            crate::util::ms_to_rfc3339(self.created_at_ms),
            self.view(),
        )
    }
}

/// All delegations of this desktop, newest last, kept in `<data dir>/delegations.json`.
#[derive(Default)]
pub struct DelegationStore {
    items: Mutex<Vec<Delegation>>,
    path: RwLock<Option<PathBuf>>,
    /// Requests whose agent is being started (parent, agent, task), see [`Self::claim`].
    starting: Mutex<HashSet<String>>,
}

/// The same request again within this time answers with the delegation it started.
pub const DUPLICATE_WINDOW_MS: i64 = 60_000;

fn request_key(parent: &str, agent: &str, task: &str) -> String {
    format!("{parent}\u{1f}{agent}\u{1f}{}", task.trim())
}

/// Held while a request's agent starts; a second identical request meanwhile is refused.
pub struct StartClaim<'a> {
    store: &'a DelegationStore,
    key: String,
}

impl Drop for StartClaim<'_> {
    fn drop(&mut self) {
        self.store.starting.lock().remove(&self.key);
    }
}

impl DelegationStore {
    /// Load the file. Delegations that were still running belong to processes that ended with the
    /// previous run of SwitchTether: they are marked interrupted.
    pub fn load(&self, path: PathBuf) {
        let mut items: Vec<Delegation> = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let now = crate::util::now_ms();
        let mut changed = false;
        for d in items.iter_mut().filter(|d| !is_terminal(&d.status)) {
            d.status = "interrupted".into();
            d.error = Some("SwitchTether was closed while the task ran.".into());
            d.finished_at_ms = Some(now);
            changed = true;
        }
        *self.items.lock() = items;
        *self.path.write() = Some(path);
        if changed {
            self.save();
        }
    }

    fn save(&self) {
        let Some(path) = self.path.read().clone() else {
            return;
        };
        let Ok(text) = serde_json::to_string(&*self.items.lock()) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }

    pub fn insert(&self, d: Delegation) {
        {
            let mut items = self.items.lock();
            items.push(d);
            while items.len() > MAX_RECORDS {
                match items.iter().position(|d| is_terminal(&d.status)) {
                    Some(i) => {
                        items.remove(i);
                    }
                    None => break,
                }
            }
        }
        self.save();
    }

    /// A delegation of the same task to the same agent from the same session that is still
    /// running or was created less than [`DUPLICATE_WINDOW_MS`] ago (a second tap, or a retry under
    /// a new command id).
    pub fn recent_duplicate(
        &self,
        parent: &str,
        agent: &str,
        task: &str,
        now_ms: i64,
    ) -> Option<Delegation> {
        let key = request_key(parent, agent, task);
        self.items
            .lock()
            .iter()
            .rev()
            .find(|d| {
                request_key(&d.parent_session_id, &d.agent, &d.task) == key
                    && (!is_terminal(&d.status) || now_ms - d.created_at_ms < DUPLICATE_WINDOW_MS)
            })
            .cloned()
    }

    /// Marks the request as starting; `None` when the same request is already starting.
    pub fn claim(&self, parent: &str, agent: &str, task: &str) -> Option<StartClaim<'_>> {
        let key = request_key(parent, agent, task);
        // The lock is released before a claim exists (its drop takes the lock again).
        let inserted = self.starting.lock().insert(key.clone());
        inserted.then(|| StartClaim { store: self, key })
    }

    pub fn get(&self, id: &str) -> Option<Delegation> {
        self.items.lock().iter().find(|d| d.id == id).cloned()
    }

    pub fn by_parent(&self, parent: &str) -> Vec<Delegation> {
        self.items
            .lock()
            .iter()
            .filter(|d| d.parent_session_id == parent)
            .cloned()
            .collect()
    }

    pub fn by_child(&self, child: &str) -> Option<Delegation> {
        self.items
            .lock()
            .iter()
            .rev()
            .find(|d| d.child_session_id == child)
            .cloned()
    }

    pub fn active(&self) -> Vec<Delegation> {
        self.items
            .lock()
            .iter()
            .filter(|d| !is_terminal(&d.status))
            .cloned()
            .collect()
    }

    /// Apply `f`; saves and returns the new record when it changed.
    pub fn update(&self, id: &str, f: impl FnOnce(&mut Delegation)) -> Option<Delegation> {
        let changed = {
            let mut items = self.items.lock();
            let d = items.iter_mut().find(|d| d.id == id)?;
            let before = d.clone();
            f(d);
            (*d != before).then(|| d.clone())
        };
        if changed.is_some() {
            self.save();
        }
        changed
    }
}

// ---------------------------------------------------------------------------------------------
// Message formats
// ---------------------------------------------------------------------------------------------

/// The child's first message: the task, the marked line, then the files as an attachment block.
pub fn compose_task(
    task: &str,
    id: &str,
    parent_id: &str,
    parent_agent: &str,
    context: &[Attachment],
    extra: &[Attachment],
) -> String {
    let mut s = task.trim().to_string();
    s.push_str("\n\n");
    s.push_str(&format!(
        "{TASK_PREFIX}{id} from {parent_id}] The user handed you this task from another coding session ({}) working in this folder.",
        agent_label(parent_agent)
    ));
    let described: Vec<&str> = context
        .iter()
        .filter_map(|a| match a.name.as_str() {
            "conversation.md" => Some("conversation.md: that session's recent conversation"),
            "turn.diff" => Some("turn.diff: the changes of its last turn"),
            "uncommitted.diff" => Some("uncommitted.diff: the repository's uncommitted changes"),
            _ => None,
        })
        .collect();
    if !described.is_empty() {
        s.push_str(&format!(
            " Its context is in the files listed below ({}).",
            described.join("; ")
        ));
    }
    s.push_str(" Finish with a self-contained final answer: it is shown to the user and may be passed back to that session.");
    let all: Vec<Attachment> = context.iter().chain(extra).cloned().collect();
    attachments::compose(&s, &all)
}

/// Splits the marked line off a child's first message: `(task, {delegationId, fromSessionId})`.
pub fn split_task(text: &str) -> Option<(String, Value)> {
    let at = if text.starts_with(TASK_PREFIX) {
        0
    } else {
        text.rfind(&format!("\n{TASK_PREFIX}"))? + 1
    };
    let line = text[at..].lines().next()?;
    let inner = &line[TASK_PREFIX.len()..line.find(']')?];
    let (id, from) = inner.split_once(" from ")?;
    Some((
        text[..at].trim_end().to_string(),
        json!({ "delegationId": id.trim(), "fromSessionId": from.trim() }),
    ))
}

/// The message that returns a child's answer to the parent's agent.
pub fn compose_result(d: &Delegation, result: &str) -> String {
    let mut header = format!("{RESULT_PREFIX}{} agent={}", d.id, d.agent);
    if let Some(m) = &d.model {
        header.push_str(&format!(" model={m}"));
    }
    if let Some(e) = &d.effort {
        header.push_str(&format!(" effort={e}"));
    }
    header.push(']');
    let quoted: Vec<String> = d.task.lines().map(|l| format!("> {l}")).collect();
    format!(
        "{header}\nThe user asked another coding agent ({}) to do this:\n{}\n\nIts final answer:\n\n{}",
        agent_label(&d.agent),
        quoted.join("\n"),
        result.trim()
    )
}

const ANSWER_MARK: &str = "\n\nIts final answer:\n\n";

/// Splits a message written by [`compose_result`]: `(text without the header, delegationResult)`.
pub fn split_result(text: &str) -> Option<(String, Value)> {
    let rest = text.strip_prefix(RESULT_PREFIX)?;
    let close = rest.find(']')?;
    let mut tokens = rest[..close].split_whitespace();
    let id = tokens.next()?;
    let mut v = json!({ "delegationId": id });
    for t in tokens {
        if let Some((k, val)) = t.split_once('=') {
            if matches!(k, "agent" | "model" | "effort") {
                v[k] = json!(val);
            }
        }
    }
    let body = rest[close + 1..]
        .trim_start_matches(['\r', '\n'])
        .to_string();
    if let Some(i) = body.find(ANSWER_MARK) {
        let task: Vec<&str> = body[..i]
            .lines()
            .filter_map(|l| l.strip_prefix("> ").or_else(|| (l == ">").then_some("")))
            .collect();
        v["task"] = json!(task.join("\n"));
        v["result"] = json!(&body[i + ANSWER_MARK.len()..]);
    }
    Some((body, v))
}

/// Run on every `user_message` before it is stored (after the attachment block was split off).
pub fn split_user_message(d: &mut EventDraft) {
    let Some(text) = d.data.get("text").and_then(Value::as_str) else {
        return;
    };
    if let Some((body, v)) = split_result(text) {
        d.data["text"] = json!(body);
        d.data["delegationResult"] = v;
    } else if let Some((task, v)) = split_task(text) {
        d.data["text"] = json!(task);
        d.data["delegation"] = v;
    }
}

// ---------------------------------------------------------------------------------------------
// Reading a session log
// ---------------------------------------------------------------------------------------------

/// The agent's last answer: its last top-level assistant message.
pub fn final_text(lg: &SessionLog) -> Option<String> {
    lg.iter()
        .filter(|e| e.parent_id.is_none() && e.kind == "assistant_message")
        .filter_map(|e| e.data.get("text").and_then(Value::as_str))
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .last()
        .map(str::to_string)
}

fn cut_tail(s: String, max: usize) -> String {
    if s.len() <= max {
        return s;
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    format!("…(earlier part left out)\n{}", &s[start..])
}

/// `(text, truncated)`: at most `max` bytes from the start.
pub fn cut_head(s: &str, max: usize) -> (String, bool) {
    if s.len() <= max {
        return (s.to_string(), false);
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    (s[..end].to_string(), true)
}

/// The last `turns` turns of a session as Markdown (user and agent messages, tool calls by name).
pub fn recent_conversation(lg: &SessionLog, turns: u32) -> String {
    let events: Vec<_> = lg.iter().filter(|e| e.parent_id.is_none()).collect();
    let starts: Vec<usize> = events
        .iter()
        .enumerate()
        .filter(|(_, e)| e.kind == "user_message")
        .map(|(i, _)| i)
        .collect();
    let from = if starts.len() > turns as usize {
        starts[starts.len() - turns as usize]
    } else {
        0
    };
    let mut out = String::new();
    for e in &events[from..] {
        let text = e
            .data
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        match e.kind.as_str() {
            "user_message" if !text.is_empty() => {
                out.push_str("## User\n\n");
                out.push_str(text);
                out.push_str("\n\n");
            }
            "assistant_message" if !text.is_empty() => {
                out.push_str("## Agent\n\n");
                out.push_str(text);
                out.push_str("\n\n");
            }
            "tool_call" => {
                let name = e.data.get("name").and_then(Value::as_str).unwrap_or("tool");
                let title = e.data.get("title").and_then(Value::as_str).unwrap_or("");
                out.push_str(&format!("- tool `{name}` {title}\n"));
            }
            _ => {}
        }
    }
    cut_tail(out, MAX_CONTEXT_FILE_BYTES)
}

/// The file changes of the session's last turn (after its last top-level user message).
pub fn last_turn_diff(lg: &SessionLog) -> String {
    let events: Vec<_> = lg.iter().collect();
    let start = events
        .iter()
        .rposition(|e| e.parent_id.is_none() && e.kind == "user_message")
        .map(|i| i + 1)
        .unwrap_or(0);
    let mut out = String::new();
    let mut seen = HashSet::new();
    for e in &events[start..] {
        if e.kind != "file_change" || !seen.insert(e.id.clone()) {
            continue;
        }
        let path = e.data.get("path").and_then(Value::as_str).unwrap_or("");
        match e.data.get("diff").and_then(Value::as_str) {
            Some(diff) if !diff.trim().is_empty() => {
                out.push_str(diff.trim_end());
                out.push('\n');
            }
            _ => {
                let change = e
                    .data
                    .get("change")
                    .and_then(Value::as_str)
                    .unwrap_or("modify");
                out.push_str(&format!("# {change}: {path}\n"));
            }
        }
    }
    cut_tail(out, MAX_CONTEXT_FILE_BYTES)
}

fn write_context_file(dir: &Path, name: &str, text: &str) -> ApiResult<Attachment> {
    std::fs::create_dir_all(dir).map_err(|e| ApiError::internal("delegation context dir", e))?;
    let path = dir.join(name);
    std::fs::write(&path, text).map_err(|e| ApiError::internal("delegation context file", e))?;
    Ok(Attachment {
        id: crate::util::new_id(),
        name: name.to_string(),
        size: text.len() as u64,
        path,
        media_type: "text/plain".into(),
    })
}

// ---------------------------------------------------------------------------------------------
// The hub
// ---------------------------------------------------------------------------------------------

impl AgentHub {
    /// Where delegations are kept (`<data dir>/delegations.json`).
    pub fn set_delegations_file(&self, path: PathBuf) {
        self.delegations.load(path);
    }

    /// The parent and delegation a session was started for, if it was.
    pub(super) fn delegated_from(&self, child: &str) -> Option<DelegatedFrom> {
        self.delegations.by_child(child).map(|d| DelegatedFrom {
            session_id: d.parent_session_id,
            delegation_id: d.id,
        })
    }

    /// `GET /v1/sessions/{id}/delegations`.
    pub fn delegations_of(&self, parent: &str) -> Value {
        let items: Vec<Value> = self
            .delegations
            .by_parent(parent)
            .iter()
            .map(Delegation::view)
            .collect();
        json!({ "items": items })
    }

    /// Hand `req.task` to a new session of `req.agent` in the folder of session `parent_id`.
    pub async fn delegate(
        &self,
        parent_id: &str,
        req: DelegateRequest,
        device_id: &str,
    ) -> ApiResult<Value> {
        if !AGENTS.contains(&req.agent.as_str()) {
            return Err(ApiError::validation("unknown agent"));
        }
        let task = req.task.trim().to_string();
        if task.is_empty() || task.chars().count() > MAX_TASK_CHARS {
            return Err(ApiError::validation("task must be 1..20000 characters"));
        }
        let return_mode = match req.return_mode.as_deref() {
            None | Some("manual") => "manual",
            Some("auto") => "auto",
            Some(_) => return Err(ApiError::validation("returnMode must be manual or auto")),
        };
        if req.context.recent_turns > MAX_RECENT_TURNS {
            return Err(ApiError::validation("recentTurns must be 0..10"));
        }
        if parent_id.starts_with("starting:") {
            return Err(ApiError::conflict(
                "The session is still starting; delegate once it has begun.",
            ));
        }
        // The same request again (a second tap while the first was still on its way, a retry under
        // a new command id): the task it started, not a second one.
        if let Some(d) =
            self.delegations
                .recent_duplicate(parent_id, &req.agent, &task, crate::util::now_ms())
        {
            return Ok(d.view());
        }
        let Some(_claim) = self.delegations.claim(parent_id, &req.agent, &task) else {
            return Err(ApiError::conflict(
                "This task is already being handed to that agent.",
            ));
        };
        if self.delegations.active().len() >= MAX_RUNNING {
            return Err(ApiError::conflict(format!(
                "At most {MAX_RUNNING} delegated tasks can run at the same time."
            )));
        }
        let parent = self
            .summary(parent_id)
            .await
            .ok_or_else(|| ApiError::not_found("unknown session"))?;
        let cwd = parent
            .cwd
            .clone()
            .filter(|c| !c.trim().is_empty())
            .ok_or_else(|| {
                ApiError::validation("This session has no folder to run the task in.")
            })?;
        let extra = if req.attachments.is_empty() {
            Vec::new()
        } else {
            self.attachments()?
                .resolve(device_id, parent_id, &req.attachments)?
        };
        let id = crate::util::new_id();
        // Context files, written under SwitchTether's attachments directory (readable by the
        // agents SwitchTether starts without a permission prompt), never into the project.
        let mut texts: Vec<(&str, String)> = Vec::new();
        if req.context.recent_turns > 0 || req.context.turn_diff {
            let log = self.ensure_loaded(&parent).await?;
            let lg = log.lock();
            if req.context.recent_turns > 0 {
                let t = recent_conversation(&lg, req.context.recent_turns);
                if !t.trim().is_empty() {
                    texts.push(("conversation.md", t));
                }
            }
            if req.context.turn_diff {
                let t = last_turn_diff(&lg);
                if !t.trim().is_empty() {
                    texts.push(("turn.diff", t));
                }
            }
        }
        if req.context.uncommitted {
            let dir = Path::new(&cwd);
            let mut t = String::new();
            for staged in [true, false] {
                if let Ok(d) = crate::git::diff(dir, None, staged).await {
                    t.push_str(&d.diff);
                }
            }
            if !t.trim().is_empty() {
                texts.push(("uncommitted.diff", cut_tail(t, MAX_CONTEXT_FILE_BYTES)));
            }
        }
        let mut context = Vec::new();
        if !texts.is_empty() {
            let store = self.attachments()?;
            let dir = store
                .root()
                .join(chrono::Local::now().format("%Y-%m-%d").to_string())
                .join(format!("dlg-{}", &id[..13]));
            for (name, text) in &texts {
                context.push(write_context_file(&dir, name, text)?);
            }
        }
        let text = compose_task(&task, &id, parent_id, &parent.agent, &context, &extra);
        let child = self
            .start_managed(
                CreateSession {
                    agent: req.agent.clone(),
                    cwd,
                    prompt: Some(text),
                    model: req.model.clone(),
                    permission_mode: req.permission_mode.clone(),
                    resume_from: None,
                    mode: None,
                    effort: req.effort.clone(),
                },
                false,
            )
            .await?;
        let d = Delegation {
            id,
            parent_session_id: parent_id.to_string(),
            child_session_id: child.id.clone(),
            agent: req.agent,
            model: child.model.clone().or(req.model),
            effort: child.effort.clone().or(req.effort),
            permission_mode: req.permission_mode,
            task,
            context: context.iter().map(|a| a.name.clone()).collect(),
            return_mode: return_mode.into(),
            status: "starting".into(),
            result: None,
            result_truncated: false,
            error: None,
            created_at_ms: crate::util::now_ms(),
            finished_at_ms: None,
            returned_at_ms: None,
            return_error: None,
            seen_busy: false,
        };
        self.delegations.insert(d.clone());
        self.publish_delegation(&d);
        // The child's summary now carries `delegatedFrom`.
        self.publish_session(&child.id);
        Ok(d.view())
    }

    /// Send the child's answer to the parent's agent (`POST /v1/delegations/{id}/return`).
    pub async fn return_delegation(&self, id: &str, device_id: &str) -> ApiResult<Value> {
        let d = self
            .delegations
            .get(id)
            .ok_or_else(|| ApiError::not_found("unknown delegation"))?;
        // The child may have been asked more since it finished: its latest answer is returned.
        let latest = self
            .find_managed(&d.child_session_id)
            .and_then(|(_, m)| final_text(&m.log().lock()));
        let Some(result) = latest.or_else(|| d.result.clone()) else {
            return Err(ApiError::conflict("The delegated task has no answer yet."));
        };
        let (result, _) = cut_head(&result, MAX_RESULT_BYTES);
        let text = compose_result(&d, &result);
        match self
            .send_message_full(&d.parent_session_id, &text, &[], &[], device_id, None)
            .await
        {
            Ok(r) => {
                let now = crate::util::now_ms();
                let d = self
                    .delegations
                    .update(id, |d| {
                        d.returned_at_ms = Some(now);
                        d.return_error = None;
                    })
                    .unwrap_or(d);
                self.publish_delegation(&d);
                Ok(
                    json!({ "returned": true, "messageUuid": r.get("messageUuid"), "delegation": d.view() }),
                )
            }
            Err(e) => {
                if let Some(d) = self
                    .delegations
                    .update(id, |d| d.return_error = Some(e.message.clone()))
                {
                    self.publish_delegation(&d);
                }
                Err(e)
            }
        }
    }

    /// Stop a delegated task (`POST /v1/delegations/{id}/cancel`): the child's turn is
    /// interrupted; the child session stays and can be continued.
    pub async fn cancel_delegation(&self, id: &str) -> ApiResult<Value> {
        let d = self
            .delegations
            .get(id)
            .ok_or_else(|| ApiError::not_found("unknown delegation"))?;
        if is_terminal(&d.status) {
            return Ok(d.view());
        }
        if let Some((_, m)) = self.find_managed(&d.child_session_id) {
            if m.liveness() == Liveness::Live {
                // Codex answers 409 when no turn runs; the task ends either way.
                let _ = m.interrupt().await;
            }
        }
        let now = crate::util::now_ms();
        let d = self
            .delegations
            .update(id, |d| {
                d.status = "interrupted".into();
                d.finished_at_ms = Some(now);
                d.error = Some("Stopped from the phone.".into());
            })
            .unwrap_or(d);
        self.publish_delegation(&d);
        Ok(d.view())
    }

    /// The delegation rows of session `session_id` that its log does not have yet. `fresh`: the
    /// log was just built and no client has read it, so rows go to their place in time;
    /// otherwise they are appended (and published).
    pub(super) fn overlay_delegations(
        &self,
        session_id: &str,
        log: &Arc<Mutex<SessionLog>>,
        fresh: bool,
    ) {
        let ds = self.delegations.by_parent(session_id);
        if ds.is_empty() {
            return;
        }
        let mut lg = log.lock();
        for d in ds {
            let draft = d.event();
            match lg.get(&draft.id) {
                Some(e) if e.data == draft.data => {}
                Some(_) => {
                    lg.upsert(draft, !fresh);
                }
                None if fresh => lg.insert_by_ts(draft),
                None => {
                    lg.upsert(draft, true);
                }
            }
        }
    }

    /// Update the row in the parent's log, if that log is loaded (otherwise it is laid in when
    /// the log is built).
    fn publish_delegation(&self, d: &Delegation) {
        let log = self
            .find_managed(&d.parent_session_id)
            .map(|(_, m)| m.log())
            .or_else(|| {
                self.loaded
                    .lock()
                    .get(&d.parent_session_id)
                    .cloned()
                    .map(|entry| entry.lock().log.clone())
            });
        if let Some(log) = log {
            log.lock().upsert(d.event(), true);
        }
    }

    /// Follow one running delegation: returns the record when it just finished.
    pub(super) fn check_delegation(&self, id: &str) -> Option<Delegation> {
        let d = self.delegations.get(id)?;
        if is_terminal(&d.status) {
            return None;
        }
        let mut status = d.status.clone();
        let mut seen_busy = d.seen_busy;
        let mut result = None;
        let mut error = None;
        match self.find_managed(&d.child_session_id) {
            None => {
                status = "failed".into();
                error = Some("The delegated session is no longer running.".to_string());
            }
            Some((_, m)) => {
                let log = m.log();
                let (state, detail, text) = {
                    let lg = log.lock();
                    let row = lg.get("status:current").map(|e| e.data.clone());
                    let field = |k: &str| {
                        row.as_ref()
                            .and_then(|r| r.get(k))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    };
                    (field("state"), field("detail"), final_text(&lg))
                };
                let live = m.liveness() == Liveness::Live;
                let st = m.status();
                if live && (st == "waiting" || m.has_pending_requests()) {
                    status = "waiting".into();
                    seen_busy = true;
                } else if live && st == "busy" {
                    status = "running".into();
                    seen_busy = true;
                } else if state.as_deref() == Some("error") {
                    status = "failed".into();
                    error = Some(detail.unwrap_or_else(|| "The agent reported an error.".into()));
                    result = text;
                } else if state.as_deref() == Some("interrupted") {
                    status = "interrupted".into();
                    result = text;
                } else if !live || seen_busy || text.is_some() {
                    match text {
                        Some(t) => {
                            status = "completed".into();
                            result = Some(t);
                        }
                        None => {
                            status = "failed".into();
                            error = Some(if live {
                                "The agent finished without an answer.".into()
                            } else {
                                "The agent process ended without an answer.".into()
                            });
                        }
                    }
                }
            }
        }
        let finished = is_terminal(&status);
        let now = crate::util::now_ms();
        let updated = self.delegations.update(id, |d| {
            d.status = status;
            d.seen_busy = seen_busy;
            if finished {
                d.finished_at_ms = Some(now);
                d.error = error;
                if let Some(r) = result {
                    let (r, cut) = cut_head(&r, MAX_RESULT_BYTES);
                    d.result = Some(r);
                    d.result_truncated = cut;
                }
            }
        })?;
        self.publish_delegation(&updated);
        finished.then_some(updated)
    }

    /// Follows running delegations: on every status change of a child session and every
    /// [`WATCH_INTERVAL`] (a turn can start and end between two status frames).
    pub(super) fn start_delegation_watch(self: &Arc<Self>, cancel: CancellationToken) {
        let hub = Arc::downgrade(self);
        let mut rx = self.bus.subscribe();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(WATCH_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                let session: Option<String> = tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tick.tick() => None,
                    f = rx.recv() => match f {
                        Ok(f) => {
                            let id = match f.topic.as_str() {
                                "session.upserted" => f.data.get("id"),
                                "session.event" if matches!(
                                    f.data.get("kind").and_then(Value::as_str),
                                    Some("status" | "approval_request" | "question" | "approval_resolved")
                                ) => f.data.get("sessionId"),
                                _ => None,
                            };
                            match id.and_then(Value::as_str) {
                                Some(id) => Some(id.to_string()),
                                None => continue,
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => None,
                        Err(_) => break,
                    },
                };
                let Some(hub) = hub.upgrade() else { break };
                let ids: Vec<String> = hub
                    .delegations
                    .active()
                    .into_iter()
                    .filter(|d| session.as_deref().is_none_or(|s| s == d.child_session_id))
                    .map(|d| d.id)
                    .collect();
                for id in ids {
                    if let Some(done) = hub.check_delegation(&id) {
                        if done.return_mode == "auto" && done.status == "completed" {
                            if let Err(e) = hub.return_delegation(&done.id, "").await {
                                log::warn!(
                                    "[delegation] could not return {}: {}",
                                    done.id,
                                    e.message
                                );
                            }
                        }
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn att(name: &str) -> Attachment {
        Attachment {
            id: "a".into(),
            name: name.into(),
            path: PathBuf::from(format!("/data/attachments/2026-12-02/dlg-x/{name}")),
            size: 1,
            media_type: "text/plain".into(),
        }
    }

    fn record() -> Delegation {
        Delegation {
            id: "d1".into(),
            parent_session_id: "claude:p".into(),
            child_session_id: "codex:c".into(),
            agent: "codex".into(),
            model: Some("gpt-5.5".into()),
            effort: Some("high".into()),
            permission_mode: None,
            task: "Review the change.\nFocus on errors.".into(),
            context: vec![],
            return_mode: "manual".into(),
            status: "starting".into(),
            result: None,
            result_truncated: false,
            error: None,
            created_at_ms: 1_764_000_000_000,
            finished_at_ms: None,
            returned_at_ms: None,
            return_error: None,
            seen_busy: false,
        }
    }

    #[test]
    fn the_task_message_splits_back_into_task_files_and_origin() {
        let text = compose_task(
            "Review this turn",
            "d1",
            "claude:p",
            "claude_code",
            &[att("conversation.md"), att("turn.diff")],
            &[att("photo.png")],
        );
        assert!(text.starts_with("Review this turn\n\n[SwitchTether delegated task d1 from claude:p] The user handed you this task from another coding session (Claude Code)"), "{text}");
        assert!(text.contains("conversation.md: that session's recent conversation; turn.diff: the changes of its last turn"));
        // Stored the way the timeline sees it: attachments first, then the delegation line.
        let mut d = EventDraft::new("u", "user_message", "t", json!({ "text": text }));
        super::super::store::split_attachment_block(&mut d, None);
        split_user_message(&mut d);
        assert_eq!(d.data["text"], "Review this turn");
        assert_eq!(d.data["delegation"]["delegationId"], "d1");
        assert_eq!(d.data["delegation"]["fromSessionId"], "claude:p");
        assert_eq!(d.data["attachments"].as_array().unwrap().len(), 3);
        assert_eq!(d.data["attachments"][2]["name"], "photo.png");
    }

    #[test]
    fn a_returned_answer_splits_into_task_and_result() {
        let msg = compose_result(&record(), "All good.\n\n> quoted line in the answer");
        assert!(msg.starts_with(
            "[SwitchTether delegation result d1 agent=codex model=gpt-5.5 effort=high]\n"
        ));
        let mut d = EventDraft::new("u", "user_message", "t", json!({ "text": msg }));
        split_user_message(&mut d);
        let v = &d.data["delegationResult"];
        assert_eq!(v["delegationId"], "d1");
        assert_eq!(v["agent"], "codex");
        assert_eq!(v["model"], "gpt-5.5");
        assert_eq!(v["effort"], "high");
        assert_eq!(v["task"], "Review the change.\nFocus on errors.");
        assert_eq!(v["result"], "All good.\n\n> quoted line in the answer");
        assert!(d.data["text"]
            .as_str()
            .unwrap()
            .starts_with("The user asked another coding agent (Codex) to do this:"));
        assert!(d.data.get("delegation").is_none());
        // Ordinary messages are left alone.
        let mut plain = EventDraft::new(
            "p",
            "user_message",
            "t",
            json!({ "text": "hello [SwitchTether delegated task" }),
        );
        split_user_message(&mut plain);
        assert_eq!(plain.data["text"], "hello [SwitchTether delegated task");
        assert!(plain.data.get("delegation").is_none());
    }

    fn ev(id: &str, kind: &'static str, ts: &str, data: Value) -> EventDraft {
        EventDraft::new(id, kind, ts, data)
    }

    #[test]
    fn context_is_read_from_the_log() {
        let mut lg = SessionLog::new("s", None);
        lg.upsert(
            ev(
                "u1",
                "user_message",
                "2026-12-02T10:00:00Z",
                json!({"text": "first"}),
            ),
            false,
        );
        lg.upsert(
            ev(
                "a1",
                "assistant_message",
                "2026-12-02T10:00:01Z",
                json!({"text": "one"}),
            ),
            false,
        );
        lg.upsert(
            ev(
                "fc0",
                "file_change",
                "2026-12-02T10:00:02Z",
                json!({"path": "old.rs", "diff": "--- a/old.rs\n+++ b/old.rs\n"}),
            ),
            false,
        );
        lg.upsert(
            ev(
                "u2",
                "user_message",
                "2026-12-02T10:01:00Z",
                json!({"text": "second"}),
            ),
            false,
        );
        lg.upsert(
            ev(
                "t1",
                "tool_call",
                "2026-12-02T10:01:01Z",
                json!({"name": "Edit", "title": "src/a.rs"}),
            ),
            false,
        );
        lg.upsert(ev("fc1", "file_change", "2026-12-02T10:01:02Z", json!({"path": "src/a.rs", "diff": "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-a\n+b\n"})), false);
        lg.upsert(
            ev(
                "fc2",
                "file_change",
                "2026-12-02T10:01:03Z",
                json!({"path": "gone.txt", "change": "delete"}),
            ),
            false,
        );
        let mut nested = ev(
            "a-sub",
            "assistant_message",
            "2026-12-02T10:01:04Z",
            json!({"text": "inside a sub-agent"}),
        );
        nested.parent_id = Some("t1".into());
        lg.upsert(nested, false);
        lg.upsert(
            ev(
                "a2",
                "assistant_message",
                "2026-12-02T10:01:05Z",
                json!({"text": "  done: two  "}),
            ),
            false,
        );

        assert_eq!(final_text(&lg).as_deref(), Some("done: two"));
        let conv = recent_conversation(&lg, 1);
        assert!(conv.starts_with("## User\n\nsecond"), "{conv}");
        assert!(conv.contains("- tool `Edit` src/a.rs") && conv.contains("## Agent\n\ndone: two"));
        assert!(!conv.contains("first") && !conv.contains("inside a sub-agent"));
        assert!(recent_conversation(&lg, 5).contains("first"));
        let diff = last_turn_diff(&lg);
        assert!(diff.contains("+++ b/src/a.rs") && diff.contains("# delete: gone.txt"));
        assert!(!diff.contains("old.rs"), "only the last turn");
    }

    #[test]
    fn the_same_request_again_is_the_same_delegation() {
        let store = DelegationStore::default();
        let mut d = record();
        d.status = "completed".into();
        store.insert(d.clone());
        let t = d.created_at_ms;
        let task = "Review the change.\nFocus on errors.";
        assert_eq!(
            store
                .recent_duplicate("claude:p", "codex", task, t + 1_000)
                .map(|d| d.id),
            Some("d1".into())
        );
        assert_eq!(
            store
                .recent_duplicate("claude:p", "codex", &format!("  {task} "), t + 1_000)
                .map(|d| d.id),
            Some("d1".into())
        );
        assert!(
            store
                .recent_duplicate("claude:p", "opencode", task, t + 1_000)
                .is_none(),
            "another agent"
        );
        assert!(
            store
                .recent_duplicate("claude:q", "codex", task, t + 1_000)
                .is_none(),
            "another session"
        );
        assert!(
            store
                .recent_duplicate("claude:p", "codex", task, t + DUPLICATE_WINDOW_MS + 1)
                .is_none(),
            "done long ago: may run again"
        );
        store.update("d1", |d| d.status = "running".into());
        assert!(
            store
                .recent_duplicate("claude:p", "codex", task, t + 10 * DUPLICATE_WINDOW_MS)
                .is_some(),
            "still running"
        );

        let first = store.claim("claude:p", "codex", "x").expect("first");
        assert!(
            store.claim("claude:p", "codex", "x").is_none(),
            "starting already"
        );
        assert!(store.claim("claude:p", "codex", "y").is_some());
        drop(first);
        assert!(
            store.claim("claude:p", "codex", "x").is_some(),
            "free again"
        );
    }

    #[test]
    fn records_survive_a_restart_and_running_ones_end_interrupted() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("delegations.json");
        let store = DelegationStore::default();
        store.load(path.clone());
        store.insert(record());
        let mut done = record();
        done.id = "d2".into();
        done.status = "completed".into();
        done.result = Some("ok".into());
        store.insert(done);
        assert_eq!(store.active().len(), 1);
        assert!(store.update("d1", |d| d.seen_busy = true).is_some());
        assert!(
            store.update("d1", |d| d.seen_busy = true).is_none(),
            "no change, no save"
        );

        let again = DelegationStore::default();
        again.load(path);
        let d1 = again.get("d1").unwrap();
        assert_eq!(d1.status, "interrupted");
        assert!(d1.error.is_some() && d1.finished_at_ms.is_some());
        assert_eq!(again.get("d2").unwrap().status, "completed");
        assert_eq!(again.by_parent("claude:p").len(), 2);
        assert_eq!(
            again.by_child("codex:c").unwrap().id,
            "d2",
            "the newest for a child"
        );
        assert!(again.active().is_empty());
    }

    #[test]
    fn rows_go_to_their_place_in_a_fresh_log() {
        let mut lg = SessionLog::new("s", None);
        lg.upsert(
            ev(
                "u1",
                "user_message",
                "2026-12-02T10:00:00.000Z",
                json!({"text": "a"}),
            ),
            false,
        );
        lg.upsert(
            ev(
                "a1",
                "assistant_message",
                "2026-12-02T10:00:05.000Z",
                json!({"text": "b"}),
            ),
            false,
        );
        lg.upsert(
            ev(
                "u2",
                "user_message",
                "2026-12-02T10:10:00+08:00",
                json!({"text": "c"}),
            ),
            false,
        );
        let mut d = record();
        d.created_at_ms = chrono::DateTime::parse_from_rfc3339("2026-12-02T10:00:03Z")
            .unwrap()
            .timestamp_millis();
        lg.insert_by_ts(d.event());
        // Times compare as instants (u2 is 02:10 UTC, earlier than the row, but the row goes
        // before the first later event, so the log order of the others never changes).
        let order: Vec<(&str, u64)> = lg.iter().map(|e| (e.id.as_str(), e.seq)).collect();
        assert_eq!(order, vec![("u1", 1), ("dlg:d1", 2), ("a1", 3), ("u2", 4)]);
        assert_eq!(lg.get("u2").unwrap().seq, 4, "the index follows");
        assert_eq!(lg.last_seq(), 4);
    }

    // -----------------------------------------------------------------------------------------
    // The hub following a delegation (the child is a fake session; starting real agents is
    // covered by the live smoke run, examples/delegation_smoke.rs).
    // -----------------------------------------------------------------------------------------

    use super::super::managed::{ImageAttachment, ManagedSession};
    use crate::agents::claude::ClaudeObserver;
    use crate::backend::UnavailableBackend;
    use crate::events::EventBus;

    struct Fake {
        agent: &'static str,
        status: Mutex<&'static str>,
        live: Mutex<bool>,
        log: Arc<Mutex<SessionLog>>,
        sent: Mutex<Vec<String>>,
        interrupted: Mutex<bool>,
    }

    impl Fake {
        fn new(id: &str, agent: &'static str, bus: Arc<EventBus>) -> Arc<Self> {
            Arc::new(Self {
                agent,
                status: Mutex::new("idle"),
                live: Mutex::new(true),
                log: Arc::new(Mutex::new(SessionLog::new(id, Some(bus)))),
                sent: Mutex::new(Vec::new()),
                interrupted: Mutex::new(false),
            })
        }
    }

    #[async_trait::async_trait]
    impl ManagedSession for Fake {
        fn agent(&self) -> &'static str {
            self.agent
        }
        fn log(&self) -> Arc<Mutex<SessionLog>> {
            self.log.clone()
        }
        fn cwd(&self) -> PathBuf {
            PathBuf::from("/p")
        }
        fn native_session_id(&self) -> Option<String> {
            None
        }
        fn status(&self) -> &'static str {
            *self.status.lock()
        }
        fn liveness(&self) -> Liveness {
            if *self.live.lock() {
                Liveness::Live
            } else {
                Liveness::Ended
            }
        }
        fn created_at_ms(&self) -> i64 {
            0
        }
        fn last_active_at_ms(&self) -> i64 {
            0
        }
        fn model(&self) -> Option<String> {
            None
        }
        fn title(&self) -> Option<String> {
            None
        }
        fn has_pending_requests(&self) -> bool {
            false
        }
        async fn send_message(&self, text: &str) -> ApiResult<()> {
            let n = {
                let mut sent = self.sent.lock();
                sent.push(text.to_string());
                sent.len()
            };
            self.log.lock().upsert(
                EventDraft::new(
                    format!("u{n}"),
                    "user_message",
                    crate::util::now_rfc3339(),
                    json!({ "text": text }),
                ),
                true,
            );
            Ok(())
        }
        async fn send_message_with_images(
            &self,
            text: &str,
            _: &[ImageAttachment],
        ) -> ApiResult<()> {
            self.send_message(text).await
        }
        async fn interrupt(&self) -> ApiResult<()> {
            *self.interrupted.lock() = true;
            Ok(())
        }
        async fn respond(
            &self,
            _: &str,
            _: &str,
            _: Option<String>,
            _: Option<Value>,
            _: Option<Value>,
            _: &str,
        ) -> ApiResult<Value> {
            Ok(Value::Null)
        }
        fn kill(&self) {
            *self.live.lock() = false;
        }
        fn origin(&self) -> &'static str {
            "vscode"
        }
    }

    fn hub() -> (Arc<AgentHub>, Arc<EventBus>) {
        let bus = EventBus::new(256);
        let hub = AgentHub::new(
            bus.clone(),
            Arc::new(UnavailableBackend),
            ClaudeObserver::new(PathBuf::from("/nonexistent"), None),
        );
        (hub, bus)
    }

    fn assistant(fake: &Fake, id: &str, text: &str) {
        fake.log.lock().upsert(
            EventDraft::new(
                id,
                "assistant_message",
                crate::util::now_rfc3339(),
                json!({ "text": text }),
            ),
            true,
        );
    }

    #[tokio::test]
    async fn a_delegation_follows_its_child_and_returns_the_answer() {
        let (hub, bus) = hub();
        let tmp = tempfile::tempdir().unwrap();
        hub.set_delegations_file(tmp.path().join("delegations.json"));
        let parent = Fake::new("claude:p", "claude_code", bus.clone());
        let child = Fake::new("codex:c", "codex", bus.clone());
        hub.register_attached("claude:p".into(), parent.clone());
        hub.register_attached("codex:c".into(), child.clone());
        hub.delegations.insert(record());
        hub.publish_delegation(&record());
        let row = || parent.log.lock().get("dlg:d1").map(|e| e.data.clone());
        assert_eq!(row().unwrap()["status"], "starting");
        assert_eq!(
            hub.managed_summary("codex:c", child.as_ref())
                .delegated_from,
            Some(DelegatedFrom {
                session_id: "claude:p".into(),
                delegation_id: "d1".into()
            })
        );

        // Idle before the turn began, nothing said yet: still starting.
        assert!(hub.check_delegation("d1").is_none());
        assert_eq!(hub.delegations.get("d1").unwrap().status, "starting");
        *child.status.lock() = "busy";
        assert!(hub.check_delegation("d1").is_none());
        assert_eq!(row().unwrap()["status"], "running");
        assistant(&child, "a1", "Looking at it…");
        assistant(&child, "a2", "Found one bug in parse().");
        *child.status.lock() = "idle";
        let done = hub.check_delegation("d1").expect("finished");
        assert_eq!(done.status, "completed");
        assert_eq!(done.result.as_deref(), Some("Found one bug in parse()."));
        assert!(done.finished_at_ms.is_some());
        assert_eq!(row().unwrap()["result"], "Found one bug in parse().");
        assert!(hub.check_delegation("d1").is_none(), "finished once");

        // The child was asked more afterwards: its latest answer goes back.
        assistant(&child, "a3", "Fixed version attached.");
        let r = hub.return_delegation("d1", "").await.unwrap();
        assert_eq!(r["returned"], true);
        let sent = parent.sent.lock()[0].clone();
        assert!(sent.starts_with(
            "[SwitchTether delegation result d1 agent=codex model=gpt-5.5 effort=high]"
        ));
        assert!(
            sent.ends_with("Its final answer:\n\nFixed version attached."),
            "{sent}"
        );
        let echoed = parent.log.lock().get("u1").cloned().unwrap();
        assert_eq!(
            echoed.data["delegationResult"]["result"],
            "Fixed version attached."
        );
        assert!(row().unwrap()["returnedAtMs"].is_i64());

        // The list for the parent.
        let list = hub.delegations_of("claude:p");
        assert_eq!(list["items"][0]["delegationId"], "d1");
        assert_eq!(list["items"][0]["childSessionId"], "codex:c");
    }

    #[tokio::test]
    async fn errors_interrupts_and_ended_children_end_the_delegation() {
        let (hub, bus) = hub();
        let child = Fake::new("codex:c", "codex", bus.clone());
        hub.register_attached("codex:c".into(), child.clone());

        // The agent reported an error.
        hub.delegations.insert(record());
        *child.status.lock() = "busy";
        hub.check_delegation("d1");
        *child.status.lock() = "idle";
        child.log.lock().upsert(
            EventDraft::new(
                "status:current",
                "status",
                "t",
                json!({ "state": "error", "detail": "rate limited" }),
            ),
            true,
        );
        let d = hub.check_delegation("d1").unwrap();
        assert_eq!(
            (d.status.as_str(), d.error.as_deref()),
            ("failed", Some("rate limited"))
        );
        assert!(
            hub.return_delegation("d1", "").await.is_err(),
            "no answer to return"
        );

        // Stopped from the phone.
        let mut d2 = record();
        d2.id = "d2".into();
        hub.delegations.insert(d2);
        child.log.lock().upsert(
            EventDraft::new(
                "status:current",
                "status",
                "t",
                json!({ "state": "running" }),
            ),
            true,
        );
        *child.status.lock() = "busy";
        let v = hub.cancel_delegation("d2").await.unwrap();
        assert_eq!(v["status"], "interrupted");
        assert!(*child.interrupted.lock());

        // The process ended before answering.
        let mut d3 = record();
        d3.id = "d3".into();
        hub.delegations.insert(d3);
        *child.live.lock() = false;
        assert_eq!(hub.check_delegation("d3").unwrap().status, "failed");

        // A child SwitchTether no longer knows.
        let mut d4 = record();
        d4.id = "d4".into();
        d4.child_session_id = "codex:gone".into();
        hub.delegations.insert(d4);
        assert_eq!(hub.check_delegation("d4").unwrap().status, "failed");
    }

    #[tokio::test]
    async fn bad_requests_are_refused_before_anything_starts() {
        let (hub, _) = hub();
        let req = |agent: &str, task: &str, ret: Option<&str>, turns: u32| DelegateRequest {
            agent: agent.into(),
            task: task.into(),
            model: None,
            effort: None,
            permission_mode: None,
            context: ContextRequest {
                recent_turns: turns,
                ..Default::default()
            },
            attachments: vec![],
            return_mode: ret.map(str::to_string),
        };
        for (r, why) in [
            (req("gemini", "x", None, 0), "unknown agent"),
            (req("codex", "  ", None, 0), "empty task"),
            (req("codex", "x", Some("later"), 0), "return mode"),
            (req("codex", "x", None, 11), "too many turns"),
        ] {
            let e = hub.delegate("claude:p", r, "dev").await.unwrap_err();
            assert_eq!(e.code, crate::error::ErrorCode::ValidationFailed, "{why}");
        }
        assert!(hub
            .delegate("starting:x", req("codex", "x", None, 0), "dev")
            .await
            .is_err());
        for i in 0..MAX_RUNNING {
            let mut d = record();
            d.id = format!("r{i}");
            hub.delegations.insert(d);
        }
        let e = hub
            .delegate("claude:p", req("codex", "x", None, 0), "dev")
            .await
            .unwrap_err();
        assert_eq!(e.code, crate::error::ErrorCode::Conflict);
        // Unknown parent once there is room.
        hub.delegations
            .update("r0", |d| d.status = "completed".into());
        let e = hub
            .delegate("claude:nope", req("codex", "x", None, 0), "dev")
            .await
            .unwrap_err();
        assert_eq!(e.code, crate::error::ErrorCode::NotFound);
    }

    #[test]
    fn wire_format_matches_the_shared_fixture() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../protocol/fixtures/delegation.json");
        let fx: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();

        let req: DelegateRequest = serde_json::from_value(fx["request"].clone()).unwrap();
        assert_eq!(
            (
                req.agent.as_str(),
                req.context.recent_turns,
                req.context.turn_diff
            ),
            ("codex", 3, true)
        );
        assert_eq!(req.permission_mode.as_deref(), Some("readOnly"));

        let v = &fx["view"];
        let s = |k: &str| v[k].as_str().map(str::to_string);
        let d = Delegation {
            id: s("delegationId").unwrap(),
            parent_session_id: s("parentSessionId").unwrap(),
            child_session_id: s("childSessionId").unwrap(),
            agent: s("agent").unwrap(),
            model: s("model"),
            effort: s("effort"),
            permission_mode: s("permissionMode"),
            task: s("task").unwrap(),
            context: vec!["conversation.md".into(), "turn.diff".into()],
            return_mode: s("returnMode").unwrap(),
            status: s("status").unwrap(),
            result: s("result"),
            result_truncated: false,
            error: None,
            created_at_ms: v["createdAtMs"].as_i64().unwrap(),
            finished_at_ms: v["finishedAtMs"].as_i64(),
            returned_at_ms: None,
            return_error: None,
            seen_busy: true,
        };
        assert_eq!(&d.view(), v);
        let mut running = d.clone();
        running.status = "running".into();
        running.result = None;
        running.finished_at_ms = None;
        let ev = running.event();
        assert_eq!(ev.id, fx["event"]["id"]);
        assert_eq!(ev.kind, fx["event"]["kind"]);
        assert_eq!(ev.ts, fx["event"]["ts"]);
        assert_eq!(ev.data, fx["event"]["data"]);

        let dir = "D:/data/attachments/2025-12-02/dlg-35c119cc-e7ea";
        let file = |name: &str| Attachment {
            id: "x".into(),
            name: name.into(),
            path: PathBuf::from(format!("{dir}/{name}")),
            size: 1,
            media_type: "text/plain".into(),
        };
        let text = compose_task(
            &d.task,
            &d.id,
            &d.parent_session_id,
            "claude_code",
            &[file("conversation.md"), file("turn.diff")],
            &[],
        );
        assert_eq!(text, fx["childTaskText"].as_str().unwrap());
        let mut lg = SessionLog::new("codex:c", None);
        let stored = lg.upsert(
            EventDraft::new("u", "user_message", "t", json!({ "text": text })),
            false,
        );
        assert_eq!(stored.data, fx["childTaskData"]);

        let returned = compose_result(&d, d.result.as_deref().unwrap());
        assert_eq!(returned, fx["returnedText"].as_str().unwrap());
        let stored = lg.upsert(
            EventDraft::new("r", "user_message", "t", json!({ "text": returned })),
            false,
        );
        assert_eq!(stored.data, fx["returnedData"]);

        let from = DelegatedFrom {
            session_id: d.parent_session_id.clone(),
            delegation_id: d.id.clone(),
        };
        assert_eq!(json!(from), fx["summaryDelegatedFrom"]);
    }
}

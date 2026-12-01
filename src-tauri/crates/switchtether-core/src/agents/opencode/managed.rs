//! OpenCode sessions SwitchTether runs on its own `opencode serve`.
//!
//! One server per session, started in the session's folder on 127.0.0.1 with a random port and
//! password (`OPENCODE_SERVER_PASSWORD`), the user's normal OpenCode configuration and login.
//! The session is driven through the server's HTTP API (the one OpenCode's TUI and SDK use):
//! `POST /session` / `GET /session/{id}`, `POST …/prompt_async`, `POST …/command`, `POST
//! …/abort`, `POST /permission/{id}/reply`, `POST /question/{id}/reply|reject`; everything that
//! happens comes back on `GET /event`. The same client attaches to a server the user's own
//! OpenCode runs ([`ManagedOpenCode::attach`]).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

use super::http::{parse_listening_line, OcClient};
use super::mapper::{answers_for_opencode, question_data, OcMapper};
use super::STATUS_ID;
use crate::agents::managed::{ImageAttachment, ManagedSession};
use crate::agents::model::{EventDraft, Liveness};
use crate::agents::store::SessionLog;
use crate::error::{ApiError, ApiResult};

#[derive(Debug, Clone)]
pub struct ManagedOpenCodeOptions {
    pub bin: PathBuf,
    pub cwd: PathBuf,
    /// Continue this OpenCode session (`ses_…`) instead of creating one.
    pub resume_session: Option<String>,
    /// With `resume_session`: fork it (OpenCode's `POST /session/{id}/fork`, a new session with
    /// the same history) instead of continuing it.
    pub fork: bool,
    /// `provider/model`; `None`: OpenCode's default.
    pub model: Option<String>,
    /// Variant of the model (OpenCode's reasoning effort), `None`: the model's default.
    pub effort: Option<String>,
    /// `crate::agents::permission` id; `None` = `default`.
    pub permission_mode: Option<String>,
    /// Folder of files attached from the phone: reading it is approved without asking.
    pub attachments_dir: Option<PathBuf>,
}

enum Pending {
    Permission { event_id: String },
    Question { event_id: String },
}

struct State {
    live: bool,
    busy: bool,
    session_id: Option<String>,
    title: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    mode: String,
    created_ms: i64,
    last_active_ms: i64,
    /// `GET /config/providers` (models, context limits).
    providers: Value,
    /// `GET /command`.
    commands: Vec<Value>,
    /// Sub-agent sessions of this session.
    children: HashSet<String>,
    /// An abort was requested: the turn's end is "interrupted".
    aborting: bool,
    last_error: Option<String>,
    /// Requests answered (request id → by whom).
    resolved: HashMap<String, String>,
}

struct Core {
    log: Arc<Mutex<SessionLog>>,
    cwd: PathBuf,
    client: OcClient,
    origin: &'static str,
    attachments_dir: Option<PathBuf>,
    state: Mutex<State>,
    mapper: Mutex<OcMapper>,
    pending: Mutex<HashMap<String, Pending>>,
    child: Mutex<Option<(Child, crate::dsh_web::ProcessTree)>>,
    pid: Option<u32>,
    cancel: CancellationToken,
}

pub struct ManagedOpenCode {
    core: Arc<Core>,
}

fn ts() -> String {
    crate::util::now_rfc3339()
}

/// Approval options of an OpenCode permission request (`once` / `always` / `reject`).
fn approval_options() -> Value {
    json!([
        { "id": "allow", "label": "Allow once" },
        { "id": "allow_session", "label": "Always allow" },
        { "id": "deny", "label": "Deny" },
    ])
}

fn approval_kind(permission: &str) -> &'static str {
    match permission {
        "bash" => "command",
        "edit" | "write" => "file_change",
        "webfetch" | "websearch" => "network",
        _ => "tool",
    }
}

/// Spawn `opencode serve` and wait for its address.
async fn start_server(
    options: &ManagedOpenCodeOptions,
    password: &str,
) -> anyhow::Result<(Child, crate::dsh_web::ProcessTree, u16)> {
    let mut cmd = Command::new(&options.bin);
    if let Some(path) = crate::util::child_path() {
        cmd.env("PATH", path);
    }
    cmd.args(["serve", "--hostname", "127.0.0.1", "--port", "0"])
        .current_dir(&options.cwd)
        .env("OPENCODE_SERVER_PASSWORD", password)
        .env("OPENCODE_SERVER_USERNAME", "opencode")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    let mut child = cmd.spawn()?;
    if let Some(pid) = child.id() {
        crate::agents::owned_pids::register(pid);
    }
    let tree = crate::dsh_web::ProcessTree::attach(&child);
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let last_err = Arc::new(Mutex::new(String::new()));
    if let Some(err) = stderr {
        let last_err = last_err.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(err).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                let l = l.trim();
                if !l.is_empty() {
                    *last_err.lock() =
                        crate::redact::redact_text(&l.chars().take(300).collect::<String>());
                }
            }
        });
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    if let Some(out) = stdout {
        tokio::spawn(async move {
            let mut tx = Some(tx);
            let mut lines = BufReader::new(out).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                if let Some(port) = parse_listening_line(&l) {
                    if let Some(t) = tx.take() {
                        let _ = t.send(port);
                    }
                }
            }
        });
    }
    match tokio::time::timeout(Duration::from_secs(90), rx).await {
        Ok(Ok(port)) => Ok((child, tree, port)),
        other => {
            tree.kill(&mut child).await;
            let detail = last_err.lock().clone();
            let what = if other.is_err() {
                "did not report its address within 90 s"
            } else {
                "exited before it was ready"
            };
            Err(anyhow::anyhow!(
                "opencode serve {what}{}",
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {detail}")
                }
            ))
        }
    }
}

impl Core {
    fn sid(&self) -> ApiResult<String> {
        self.state
            .lock()
            .session_id
            .clone()
            .ok_or_else(|| ApiError::conflict("the OpenCode session is not open yet"))
    }

    fn set_status_row(&self, state: &str, detail: Option<&str>) {
        let mut data = json!({ "state": state });
        if let Some(d) = detail {
            data["detail"] = json!(d);
        }
        if self
            .log
            .lock()
            .get(STATUS_ID)
            .is_some_and(|e| e.data == data)
        {
            return;
        }
        self.log
            .lock()
            .upsert(EventDraft::new(STATUS_ID, "status", ts(), data), true);
    }

    fn system(&self, id: String, subtype: &str, text: &str) {
        self.log.lock().upsert(
            EventDraft::new(
                id,
                "system",
                ts(),
                json!({ "subtype": subtype, "text": text }),
            ),
            true,
        );
    }

    fn touch(&self) {
        self.state.lock().last_active_ms = crate::util::now_ms();
    }

    fn ours(&self, sid: Option<&str>) -> bool {
        let st = self.state.lock();
        sid.is_some() && sid == st.session_id.as_deref()
    }

    fn ours_or_child(&self, sid: Option<&str>) -> bool {
        let st = self.state.lock();
        let Some(s) = sid else { return false };
        Some(s) == st.session_id.as_deref() || st.children.contains(s)
    }

    /// The model to run with (`provider/model`): chosen on the phone, else the session's last.
    fn model_for_prompt(&self) -> Option<(String, String)> {
        let chosen = self.state.lock().model.clone();
        chosen
            .or_else(|| self.mapper.lock().last_model())
            .and_then(|m| super::split_model(&m))
    }

    fn prompt_body(&self, parts: Vec<Value>) -> Value {
        let (mode, effort) = {
            let st = self.state.lock();
            (st.mode.clone(), st.effort.clone())
        };
        let mut body = json!({ "parts": parts, "agent": super::agent_for_mode(&mode) });
        if let Some((p, m)) = self.model_for_prompt() {
            body["model"] = json!({ "providerID": p, "modelID": m });
        }
        if let Some(e) = effort {
            body["variant"] = json!(e);
        }
        body
    }

    /// One server event.
    async fn on_event(self: &Arc<Self>, ev: Value) {
        let kind = ev.get("type").and_then(Value::as_str).unwrap_or_default();
        let p = ev.get("properties").cloned().unwrap_or(Value::Null);
        let sid_of = |v: &Value| v.get("sessionID").and_then(Value::as_str).map(String::from);
        match kind {
            "message.updated" => {
                let info = p.get("info").cloned().unwrap_or(Value::Null);
                if self.ours(info.get("sessionID").and_then(Value::as_str)) {
                    self.touch();
                    let mut log = self.log.lock();
                    self.mapper.lock().message(&info, &mut log, true);
                }
            }
            "message.part.updated" => {
                let part = p.get("part").cloned().unwrap_or(Value::Null);
                if self.ours(part.get("sessionID").and_then(Value::as_str)) {
                    self.touch();
                    let mut log = self.log.lock();
                    let mut m = self.mapper.lock();
                    m.part(&part, &mut log, true);
                    let kids: Vec<String> = m.subagents.keys().cloned().collect();
                    drop(m);
                    drop(log);
                    self.state.lock().children.extend(kids);
                }
            }
            "message.part.delta" if self.ours(sid_of(&p).as_deref()) => {
                let (Some(pid), Some(field), Some(delta)) = (
                    p.get("partID").and_then(Value::as_str),
                    p.get("field").and_then(Value::as_str),
                    p.get("delta").and_then(Value::as_str),
                ) else {
                    return;
                };
                let mut log = self.log.lock();
                self.mapper.lock().delta(pid, field, delta, &mut log, true);
            }
            "session.status" => {
                if !self.ours(sid_of(&p).as_deref()) {
                    return;
                }
                match p.pointer("/status/type").and_then(Value::as_str) {
                    Some("busy") => {
                        self.state.lock().busy = true;
                        if self.pending.lock().is_empty() {
                            self.set_status_row("running", None);
                        }
                    }
                    Some("retry") => {
                        self.state.lock().busy = true;
                        let attempt = p
                            .pointer("/status/attempt")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let msg = p
                            .pointer("/status/message")
                            .and_then(Value::as_str)
                            .map(crate::redact::redact_text)
                            .unwrap_or_default();
                        self.system(
                            format!("retry:{}:{attempt}", crate::util::now_ms() / 60_000),
                            "retry",
                            &format!("Retrying (attempt {attempt}): {msg}"),
                        );
                        self.set_status_row("running", Some(&msg));
                    }
                    Some("idle") => self.turn_ended(),
                    _ => {}
                }
            }
            "session.idle" if self.ours(sid_of(&p).as_deref()) => self.turn_ended(),
            "session.error" => {
                if !self.ours(sid_of(&p).as_deref()) {
                    return;
                }
                let name = p
                    .pointer("/error/name")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if name == "MessageAbortedError" {
                    return;
                }
                let msg = p
                    .pointer("/error/data/message")
                    .or_else(|| p.pointer("/error/message"))
                    .and_then(Value::as_str)
                    .unwrap_or(name);
                let msg = crate::redact::redact_text(&crate::agents::model::preview(msg, 2000).0);
                // The failed step's message usually carries the same error (`err:<message>`).
                let dup = {
                    let log = self.log.lock();
                    let skip = log.len().saturating_sub(30);
                    let found = log.iter().skip(skip).any(|e| {
                        e.kind == "error"
                            && e.data.get("message").and_then(Value::as_str) == Some(msg.as_str())
                    });
                    found
                };
                self.state.lock().last_error = Some(msg.clone());
                if !dup {
                    self.log.lock().upsert(
                        EventDraft::new(
                            format!("serr:{}", crate::util::now_ms()),
                            "error",
                            ts(),
                            json!({ "message": msg }),
                        ),
                        true,
                    );
                }
            }
            "session.created" | "session.updated" => {
                let info = p.get("info").cloned().unwrap_or(Value::Null);
                let id = info.get("id").and_then(Value::as_str).unwrap_or_default();
                let parent = info.get("parentID").and_then(Value::as_str);
                let mine = self.ours(Some(id));
                if !mine && parent.is_some() && self.ours_or_child(parent) {
                    self.state.lock().children.insert(id.to_string());
                }
                if mine {
                    if let Some(t) = info
                        .get("title")
                        .and_then(Value::as_str)
                        .filter(|t| !super::db::is_placeholder_title(t))
                    {
                        self.state.lock().title = Some(crate::redact::redact_text(t));
                    }
                }
            }
            "permission.asked" => {
                if !self.ours_or_child(sid_of(&p).as_deref()) {
                    return;
                }
                self.on_permission(p).await;
            }
            "permission.replied" => {
                let rid = p
                    .get("requestID")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let reply = p.get("reply").and_then(Value::as_str).unwrap_or("once");
                let decision = match reply {
                    "always" => "allow_session",
                    "reject" => "deny",
                    _ => "allow",
                };
                self.resolve_elsewhere(rid, decision, None);
            }
            "question.asked" => {
                if !self.ours_or_child(sid_of(&p).as_deref()) {
                    return;
                }
                self.on_question(&p);
            }
            "question.replied" => {
                let rid = p
                    .get("requestID")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                self.resolve_elsewhere(
                    rid,
                    "answer",
                    p.get("answers").and_then(Value::as_array).cloned(),
                );
            }
            "question.rejected" => {
                let rid = p
                    .get("requestID")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                self.resolve_elsewhere(rid, "cancelled", None);
            }
            _ => {}
        }
    }

    fn turn_ended(&self) {
        let (was_busy, aborting) = {
            let mut st = self.state.lock();
            let was = st.busy;
            st.busy = false;
            let a = st.aborting;
            st.aborting = false;
            (was, a)
        };
        self.touch();
        if !was_busy && !aborting {
            // Repeated idle signals (`session.status` and `session.idle`) change nothing.
            if self
                .log
                .lock()
                .get(STATUS_ID)
                .is_some_and(|e| e.data["state"] != json!("running"))
            {
                return;
            }
        }
        self.cancel_pending("agent");
        self.set_status_row(if aborting { "interrupted" } else { "idle" }, None);
    }

    async fn on_permission(self: &Arc<Self>, p: Value) {
        let Some(rid) = p.get("id").and_then(Value::as_str).map(String::from) else {
            return;
        };
        let permission = p
            .get("permission")
            .and_then(Value::as_str)
            .unwrap_or("tool")
            .to_string();
        let patterns: Vec<String> = p
            .get("patterns")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect();
        // Files attached from the phone live outside the project: reading them needs no prompt.
        let attachment_read = permission == "external_directory"
            && !patterns.is_empty()
            && self.attachments_dir.as_ref().is_some_and(|dir| {
                let root = dir.to_string_lossy().replace('\\', "/").to_lowercase();
                patterns
                    .iter()
                    .all(|pat| pat.replace('\\', "/").to_lowercase().starts_with(&root))
            });
        let mode = self.state.lock().mode.clone();
        if attachment_read || super::auto_approves(&mode, &permission) {
            let _ = self
                .client
                .call(
                    "POST",
                    &format!("/permission/{rid}/reply"),
                    Some(&json!({ "reply": "once" })),
                )
                .await;
            self.state.lock().resolved.insert(rid, "auto".into());
            return;
        }
        let call = p
            .pointer("/tool/callID")
            .and_then(Value::as_str)
            .map(String::from);
        let mut meta = p.get("metadata").cloned().unwrap_or(Value::Null);
        crate::redact::redact_json(&mut meta);
        let command = meta.get("command").cloned().or_else(|| {
            (permission == "bash")
                .then(|| patterns.first().map(|x| json!(x)))
                .flatten()
        });
        let title = {
            let log = self.log.lock();
            call.as_deref()
                .and_then(|c| self.mapper.lock().call_title(c, &log))
        }
        .unwrap_or_else(|| {
            let what = patterns.first().map(String::as_str).unwrap_or("");
            crate::redact::redact_text(format!("{permission} {what}").trim())
        });
        let detail = match permission.as_str() {
            "external_directory" => format!("Access outside the project: {}", patterns.join(", ")),
            "doom_loop" => "The agent repeated the same tool call several times. Continue?".into(),
            _ => patterns.join("\n"),
        };
        let always: Vec<Value> = p
            .get("always")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let event_id = format!("ap:{rid}");
        let mut d = EventDraft::new(
            &event_id,
            "approval_request",
            ts(),
            json!({
                "requestId": rid,
                "kind": approval_kind(&permission),
                "title": title,
                "detail": crate::redact::redact_text(&detail),
                "toolName": permission,
                "command": command,
                "cwd": self.cwd.to_string_lossy(),
                "input": meta,
                "always": always,
                "options": approval_options(),
                "resolved": false,
                "toolUseId": call,
                "sessionId": p.get("sessionID"),
            }),
        );
        d.parent_id = call.map(|c| format!("tc:{c}"));
        self.log.lock().upsert(d, true);
        self.pending
            .lock()
            .insert(rid, Pending::Permission { event_id });
        self.set_status_row("waiting_approval", None);
    }

    fn on_question(&self, p: &Value) {
        let Some(rid) = p.get("id").and_then(Value::as_str).map(String::from) else {
            return;
        };
        let call = p
            .pointer("/tool/callID")
            .and_then(Value::as_str)
            .map(String::from);
        let event_id = match &call {
            Some(c) => format!("q:{c}"),
            None => format!("q:{rid}"),
        };
        let mut d = EventDraft::new(&event_id, "question", ts(), question_data(p, Some(&rid)));
        d.parent_id = call.map(|c| format!("tc:{c}"));
        self.log.lock().upsert(d, true);
        self.pending
            .lock()
            .insert(rid, Pending::Question { event_id });
        self.set_status_row("waiting_input", None);
    }

    /// A request answered somewhere else (the user's own OpenCode window, or OpenCode itself).
    fn resolve_elsewhere(&self, rid: &str, decision: &str, answers: Option<Vec<Value>>) {
        let Some(p) = self.pending.lock().remove(rid) else {
            return;
        };
        self.state
            .lock()
            .resolved
            .insert(rid.to_string(), "desktop".into());
        let event_id = match &p {
            Pending::Permission { event_id } | Pending::Question { event_id } => event_id.clone(),
        };
        self.log.lock().update(&event_id, true, |e| {
            e.data["resolved"] = json!(true);
            e.data["decision"] = json!(decision);
            e.data["by"] = json!("desktop");
            if let Some(a) = &answers {
                let map = super::mapper::answers_map(&e.data, a);
                crate::agents::model::record_answers(&mut e.data, &map);
            }
        });
        if self.pending.lock().is_empty() && self.state.lock().busy {
            self.set_status_row("running", None);
        }
    }

    /// Open requests end with the turn or the process: marked cancelled.
    fn cancel_pending(&self, by: &str) {
        let pending: Vec<(String, Pending)> = self.pending.lock().drain().collect();
        for (rid, p) in pending {
            self.state.lock().resolved.insert(rid, by.into());
            let event_id = match p {
                Pending::Permission { event_id } | Pending::Question { event_id } => event_id,
            };
            self.log.lock().update(&event_id, true, |e| {
                e.data["resolved"] = json!(true);
                e.data["decision"] = json!("cancelled");
                e.data["by"] = json!(by);
            });
        }
    }

    fn on_exit(&self) {
        {
            let mut st = self.state.lock();
            if !st.live {
                return;
            }
            st.live = false;
            st.busy = false;
            st.last_active_ms = crate::util::now_ms();
        }
        self.cancel_pending("agent");
    }

    async fn refresh_lists(self: &Arc<Self>) {
        if let Ok(v) = self.client.call("GET", "/config/providers", None).await {
            self.state.lock().providers = v;
        }
        if let Ok(v) = self.client.call("GET", "/command", None).await {
            self.state.lock().commands = super::commands_from_server(&v);
        }
    }

    fn context_limit(&self, model: &str) -> Option<u64> {
        let (p, m) = super::split_model(model)?;
        let st = self.state.lock();
        st.providers
            .get("providers")
            .and_then(Value::as_array)?
            .iter()
            .find(|x| x.get("id").and_then(Value::as_str) == Some(p.as_str()))?
            .pointer(&format!(
                "/models/{}/limit/context",
                m.replace('~', "~0").replace('/', "~1")
            ))
            .and_then(Value::as_u64)
    }

    fn context_usage(&self) -> Value {
        let used = self.mapper.lock().last_context_tokens;
        let model = self
            .state
            .lock()
            .model
            .clone()
            .or_else(|| self.mapper.lock().last_model());
        let max = model.as_deref().and_then(|m| self.context_limit(m));
        let pct = max
            .filter(|m| *m > 0)
            .map(|m| ((used as f64 / m as f64) * 1000.0).round() / 10.0);
        json!({ "totalTokens": used, "maxTokens": max, "percentage": pct, "categories": [] })
    }

    fn commands(&self) -> Vec<Value> {
        let mut out = super::builtin_commands();
        let server = self.state.lock().commands.clone();
        for c in server {
            if !out.iter().any(|o| o["name"] == c["name"]) {
                out.push(c);
            }
        }
        out
    }

    /// A message starting with `/`: OpenCode's built-ins (through the API) or a command / skill
    /// the server knows. `Ok(false)`: not a command, send it as text.
    async fn slash(self: &Arc<Self>, text: &str) -> ApiResult<bool> {
        let Some((name, args)) = super::parse_slash(text) else {
            return Ok(false);
        };
        let sid = self.sid()?;
        let typed = |me: &Arc<Self>| {
            // The typed command is the user's bubble (the phone's optimistic one is matched by text).
            me.log.lock().upsert(
                EventDraft::new(
                    format!("cmd:{}", crate::util::new_id()),
                    "user_message",
                    ts(),
                    json!({ "text": text, "source": "phone" }),
                ),
                true,
            );
        };
        match name.as_str() {
            "compact" | "summarize" => {
                let (p, m) = self.model_for_prompt().ok_or_else(|| {
                    ApiError::validation("Choose a model first: /compact needs one")
                })?;
                typed(self);
                self.state.lock().busy = true;
                self.set_status_row("running", Some("compacting"));
                let me = self.clone();
                tokio::spawn(async move {
                    let r = me
                        .client
                        .call_with_timeout(
                            "POST",
                            &format!("/session/{sid}/summarize"),
                            Some(&json!({ "providerID": p, "modelID": m })),
                            Duration::from_secs(600),
                        )
                        .await;
                    if let Err(e) = r {
                        me.system(
                            format!("cmd-err:{}", crate::util::new_id()),
                            "command",
                            &e.message,
                        );
                    }
                });
                Ok(true)
            }
            "undo" => {
                let last_user = {
                    let log = self.log.lock();
                    log.iter()
                        .filter(|e| e.kind == "user_message")
                        .filter_map(|e| e.id.strip_prefix("ocu:").map(String::from))
                        .last()
                };
                let msg = last_user.ok_or_else(|| ApiError::validation("Nothing to undo"))?;
                typed(self);
                self.client
                    .call(
                        "POST",
                        &format!("/session/{sid}/revert"),
                        Some(&json!({ "messageID": msg })),
                    )
                    .await?;
                self.log.lock().update(&format!("ocu:{msg}"), true, |e| {
                    e.data["reverted"] = json!(true);
                });
                self.system(
                    format!("cmd:{}", crate::util::new_id()),
                    "command",
                    "Undid the last message and its file changes (/redo restores them).",
                );
                Ok(true)
            }
            "redo" => {
                typed(self);
                self.client
                    .call(
                        "POST",
                        &format!("/session/{sid}/unrevert"),
                        Some(&json!({})),
                    )
                    .await?;
                self.system(
                    format!("cmd:{}", crate::util::new_id()),
                    "command",
                    "Restored what /undo removed.",
                );
                Ok(true)
            }
            "share" => {
                typed(self);
                let v = self
                    .client
                    .call("POST", &format!("/session/{sid}/share"), Some(&json!({})))
                    .await?;
                let url = v
                    .pointer("/share/url")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                self.system(
                    format!("cmd:{}", crate::util::new_id()),
                    "command",
                    &if url.is_empty() {
                        "Shared.".to_string()
                    } else {
                        format!("Shared: {url}")
                    },
                );
                Ok(true)
            }
            "unshare" => {
                typed(self);
                self.client
                    .call("DELETE", &format!("/session/{sid}/share"), None)
                    .await?;
                self.system(
                    format!("cmd:{}", crate::util::new_id()),
                    "command",
                    "No longer shared.",
                );
                Ok(true)
            }
            _ => {
                if self.state.lock().commands.is_empty() {
                    self.refresh_lists().await;
                }
                let known = self
                    .state
                    .lock()
                    .commands
                    .iter()
                    .any(|c| c.get("name").and_then(Value::as_str) == Some(name.as_str()));
                if !known {
                    return Ok(false);
                }
                typed(self);
                let (mode, effort) = {
                    let st = self.state.lock();
                    (st.mode.clone(), st.effort.clone())
                };
                let mut body = json!({
                    "command": name, "arguments": args, "agent": super::agent_for_mode(&mode),
                });
                if let Some((p, m)) = self.model_for_prompt() {
                    body["model"] = json!(format!("{p}/{m}"));
                }
                if let Some(e) = effort {
                    body["variant"] = json!(e);
                }
                // The command's expanded prompt is not something the user typed.
                self.mapper.lock().hide_next_user_message();
                self.state.lock().busy = true;
                self.set_status_row("running", None);
                let me = self.clone();
                tokio::spawn(async move {
                    // Answers when the command's turn is over.
                    if let Err(e) = me
                        .client
                        .call_with_timeout(
                            "POST",
                            &format!("/session/{sid}/command"),
                            Some(&body),
                            Duration::from_secs(3600),
                        )
                        .await
                    {
                        me.log.lock().upsert(
                            EventDraft::new(
                                format!("cmd-err:{}", crate::util::new_id()),
                                "error",
                                ts(),
                                json!({ "message": e.message }),
                            ),
                            true,
                        );
                    }
                });
                Ok(true)
            }
        }
    }

    async fn rename(&self, title: &str) -> ApiResult<Value> {
        if title.chars().count() > 200 {
            return Err(ApiError::validation("title too long"));
        }
        let sid = self.sid()?;
        self.client
            .call(
                "PATCH",
                &format!("/session/{sid}"),
                Some(&json!({ "title": title })),
            )
            .await?;
        self.state.lock().title = Some(title.to_string());
        Ok(json!({ "title": title }))
    }

    fn apply_mode(&self, mode: &str) -> ApiResult<String> {
        let mode = crate::agents::permission::normalize("opencode", mode)
            .ok_or_else(|| ApiError::validation("unknown permission mode"))?;
        self.state.lock().mode = mode.to_string();
        Ok(mode.to_string())
    }
}

impl ManagedOpenCode {
    /// Starts `opencode serve` in `options.cwd` and opens (or continues) the session.
    pub async fn spawn(
        options: ManagedOpenCodeOptions,
        log: Arc<Mutex<SessionLog>>,
    ) -> anyhow::Result<Arc<Self>> {
        let password = crate::util::random_token();
        let (child, tree, port) = start_server(&options, &password).await?;
        let pid = child.id();
        let client = OcClient::new(
            port,
            "opencode",
            &password,
            Some(options.cwd.to_string_lossy().into_owned()),
        );
        let me = Self::connect(client, &options, log, "managed", Some((child, tree)), pid).await;
        match me {
            Ok(m) => Ok(m),
            Err(e) => Err(e),
        }
    }

    /// Controls a session on a server that is already running (the user's own OpenCode started
    /// through the takeover launcher, or a test server). `origin` is the window's origin.
    pub async fn attach(
        client: OcClient,
        options: &ManagedOpenCodeOptions,
        log: Arc<Mutex<SessionLog>>,
        origin: &'static str,
    ) -> anyhow::Result<Arc<Self>> {
        Self::connect(client, options, log, origin, None, None).await
    }

    async fn connect(
        client: OcClient,
        options: &ManagedOpenCodeOptions,
        log: Arc<Mutex<SessionLog>>,
        origin: &'static str,
        child: Option<(Child, crate::dsh_web::ProcessTree)>,
        pid: Option<u32>,
    ) -> anyhow::Result<Arc<Self>> {
        let now = crate::util::now_ms();
        let mode = options
            .permission_mode
            .as_deref()
            .and_then(|m| crate::agents::permission::normalize("opencode", m))
            .unwrap_or("default")
            .to_string();
        let core = Arc::new(Core {
            log,
            cwd: options.cwd.clone(),
            client,
            origin,
            attachments_dir: options.attachments_dir.clone(),
            state: Mutex::new(State {
                live: true,
                busy: false,
                session_id: None,
                title: None,
                model: options.model.clone(),
                effort: options.effort.clone(),
                mode,
                created_ms: now,
                last_active_ms: now,
                providers: Value::Null,
                commands: Vec::new(),
                children: HashSet::new(),
                aborting: false,
                last_error: None,
                resolved: HashMap::new(),
            }),
            mapper: Mutex::new(OcMapper::new(Some(
                options.cwd.to_string_lossy().into_owned(),
            ))),
            pending: Mutex::new(HashMap::new()),
            child: Mutex::new(child),
            pid,
            cancel: CancellationToken::new(),
        });
        let me = Arc::new(Self { core: core.clone() });
        if let Err(e) = me.open(options).await {
            me.kill();
            return Err(e);
        }
        Ok(me)
    }

    async fn open(&self, options: &ManagedOpenCodeOptions) -> anyhow::Result<()> {
        let core = self.core.clone();
        // Subscribe first: nothing that happens after the session opens is missed.
        let mut rx = core
            .client
            .events("/event")
            .await
            .map_err(|e| anyhow::anyhow!("event stream: {e}"))?;
        let sid = match &options.resume_session {
            Some(id) if options.fork => {
                let v = core
                    .client
                    .call("POST", &format!("/session/{id}/fork"), Some(&json!({})))
                    .await
                    .map_err(|e| anyhow::anyhow!("fork session {id}: {}", e.message))?;
                v.get("id")
                    .and_then(Value::as_str)
                    .map(String::from)
                    .ok_or_else(|| anyhow::anyhow!("OpenCode did not return the fork's id"))?
            }
            Some(id) => {
                let v = core
                    .client
                    .call("GET", &format!("/session/{id}"), None)
                    .await
                    .map_err(|e| anyhow::anyhow!("open session {id}: {}", e.message))?;
                if let Some(t) = v
                    .get("title")
                    .and_then(Value::as_str)
                    .filter(|t| !super::db::is_placeholder_title(t))
                {
                    core.state.lock().title = Some(crate::redact::redact_text(t));
                }
                if let Some(c) = v.pointer("/time/created").and_then(Value::as_i64) {
                    core.state.lock().created_ms = c;
                }
                id.clone()
            }
            None => {
                let v = core
                    .client
                    .call("POST", "/session", Some(&json!({})))
                    .await
                    .map_err(|e| anyhow::anyhow!("create session: {}", e.message))?;
                v.get("id")
                    .and_then(Value::as_str)
                    .map(String::from)
                    .ok_or_else(|| anyhow::anyhow!("OpenCode did not return a session id"))?
            }
        };
        core.state.lock().session_id = Some(sid.clone());
        // What the session already holds (a continued conversation): the mapper learns its
        // messages and tool calls so live updates extend them. The hub preloaded the history into
        // the log; replaying it here only updates those events in place.
        if options.resume_session.is_some() {
            if let Ok(v) = core
                .client
                .call("GET", &format!("/session/{sid}/message"), None)
                .await
            {
                // A fork's copied history has ids of its own: shown from here (the hub preloads
                // only a continued session's history).
                let publish = options.fork;
                let mut log = core.log.lock();
                let mut m = core.mapper.lock();
                for item in v.as_array().into_iter().flatten() {
                    if let Some(info) = item.get("info") {
                        let mut open = info.clone();
                        if let Some(t) = open.get_mut("time").and_then(Value::as_object_mut) {
                            t.remove("completed");
                        }
                        m.message(&open, &mut log, publish);
                        for part in item
                            .get("parts")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                        {
                            m.part(part, &mut log, publish);
                        }
                        m.message(info, &mut log, publish);
                    }
                }
                let kids: Vec<String> = m.subagents.keys().cloned().collect();
                drop(m);
                drop(log);
                core.state.lock().children.extend(kids);
            }
            if let Ok(v) = core.client.call("GET", "/session/status", None).await {
                if v.pointer(&format!("/{sid}/type")).and_then(Value::as_str) == Some("busy") {
                    core.state.lock().busy = true;
                }
            }
            // Requests already open (a session the user's own window started).
            if let Ok(v) = core.client.call("GET", "/permission", None).await {
                for p in v.as_array().into_iter().flatten() {
                    if core.ours_or_child(p.get("sessionID").and_then(Value::as_str)) {
                        core.on_permission(p.clone()).await;
                    }
                }
            }
            if let Ok(v) = core.client.call("GET", "/question", None).await {
                for q in v.as_array().into_iter().flatten() {
                    if core.ours_or_child(q.get("sessionID").and_then(Value::as_str)) {
                        core.on_question(q);
                    }
                }
            }
        }
        if core.state.lock().model.is_none() {
            core.state.lock().model = core.mapper.lock().last_model();
        }
        let state = if core.state.lock().busy {
            "running"
        } else {
            "idle"
        };
        if core.pending.lock().is_empty() {
            core.set_status_row(state, None);
        }
        // Events.
        let ev_core = core.clone();
        let cancel = core.cancel.clone();
        tokio::spawn(async move {
            loop {
                let ev = tokio::select! {
                    _ = cancel.cancelled() => break,
                    ev = rx.recv() => ev,
                };
                match ev {
                    Some(v) => ev_core.on_event(v).await,
                    None => break,
                }
            }
            ev_core.on_exit();
        });
        // The server process.
        let exit_core = core.clone();
        let cancel = core.cancel.clone();
        tokio::spawn(async move {
            loop {
                let exited = {
                    let mut g = exit_core.child.lock();
                    match g.as_mut() {
                        Some((c, _)) => !matches!(c.try_wait(), Ok(None)),
                        None => false,
                    }
                };
                if exited {
                    exit_core.on_exit();
                    break;
                }
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                }
            }
        });
        let lists = core.clone();
        tokio::spawn(async move { lists.refresh_lists().await });
        Ok(())
    }

    /// Sub-agent sessions of this session.
    pub fn children(&self) -> Vec<String> {
        self.core.state.lock().children.iter().cloned().collect()
    }
}

#[async_trait]
impl ManagedSession for ManagedOpenCode {
    fn agent(&self) -> &'static str {
        "opencode"
    }
    fn log(&self) -> Arc<Mutex<SessionLog>> {
        self.core.log.clone()
    }
    fn cwd(&self) -> PathBuf {
        self.core.cwd.clone()
    }
    fn native_session_id(&self) -> Option<String> {
        self.core.state.lock().session_id.clone()
    }
    fn pid(&self) -> Option<u32> {
        self.core.pid
    }
    fn status(&self) -> &'static str {
        let st = self.core.state.lock();
        if !st.live {
            return "completed";
        }
        drop(st);
        if !self.core.pending.lock().is_empty() {
            "waiting"
        } else if self.core.state.lock().busy {
            "busy"
        } else {
            "idle"
        }
    }
    fn liveness(&self) -> Liveness {
        if self.core.state.lock().live {
            Liveness::Live
        } else {
            Liveness::Ended
        }
    }
    fn created_at_ms(&self) -> i64 {
        self.core.state.lock().created_ms
    }
    fn last_active_at_ms(&self) -> i64 {
        self.core.state.lock().last_active_ms
    }
    fn model(&self) -> Option<String> {
        self.core.state.lock().model.clone()
    }
    fn effort(&self) -> Option<String> {
        self.core.state.lock().effort.clone()
    }
    fn title(&self) -> Option<String> {
        self.core.state.lock().title.clone()
    }
    fn has_pending_requests(&self) -> bool {
        !self.core.pending.lock().is_empty()
    }
    fn supports_images(&self) -> bool {
        true
    }
    fn origin(&self) -> &'static str {
        self.core.origin
    }

    async fn send_message(&self, text: &str) -> ApiResult<()> {
        self.send_message_with_images(text, &[]).await
    }

    async fn send_message_with_images(
        &self,
        text: &str,
        images: &[ImageAttachment],
    ) -> ApiResult<()> {
        if !self.core.state.lock().live {
            return Err(ApiError::conflict("the OpenCode server has exited"));
        }
        if images.is_empty() && self.core.slash(text).await? {
            self.core.touch();
            return Ok(());
        }
        let sid = self.core.sid()?;
        let mut parts = vec![json!({ "type": "text", "text": text })];
        for (i, img) in images.iter().enumerate() {
            parts.push(json!({
                "type": "file",
                "mime": img.media_type,
                "filename": img.name.clone().unwrap_or_else(|| format!("image-{}", i + 1)),
                "url": format!("data:{};base64,{}", img.media_type, img.data_base64),
            }));
        }
        self.core.mapper.lock().expect_phone_message(text);
        let body = self.core.prompt_body(parts);
        // OpenCode queues a message sent while a turn runs and answers it next.
        self.core
            .client
            .call("POST", &format!("/session/{sid}/prompt_async"), Some(&body))
            .await?;
        self.core.state.lock().busy = true;
        self.core.touch();
        if self.core.pending.lock().is_empty() {
            self.core.set_status_row("running", None);
        }
        Ok(())
    }

    async fn interrupt(&self) -> ApiResult<()> {
        let sid = self.core.sid()?;
        self.core.state.lock().aborting = true;
        let kids = self.children();
        self.core
            .client
            .call("POST", &format!("/session/{sid}/abort"), Some(&json!({})))
            .await?;
        for k in kids {
            let _ = self
                .core
                .client
                .call("POST", &format!("/session/{k}/abort"), Some(&json!({})))
                .await;
        }
        self.core.cancel_pending("phone");
        Ok(())
    }

    async fn respond(
        &self,
        request_id: &str,
        decision: &str,
        message: Option<String>,
        _updated_input: Option<Value>,
        answers: Option<Value>,
        by: &str,
    ) -> ApiResult<Value> {
        let pending = {
            let mut p = self.core.pending.lock();
            match p.remove(request_id) {
                Some(x) => x,
                None => {
                    let by = self.core.state.lock().resolved.get(request_id).cloned();
                    return Err(match by {
                        Some(b) => ApiError::conflict("this request was already answered")
                            .with_details(json!({ "resolvedBy": b })),
                        None => ApiError::not_found("no such pending request"),
                    });
                }
            }
        };
        let restore = |p: Pending| {
            self.core.pending.lock().insert(request_id.to_string(), p);
        };
        let (event_id, recorded_answers) = match &pending {
            Pending::Permission { event_id } => {
                let reply = match decision {
                    "allow" => "once",
                    "allow_session" => "always",
                    "deny" | "abort" => "reject",
                    d => {
                        let e = ApiError::validation(format!("unknown decision '{d}'"));
                        restore(pending);
                        return Err(e);
                    }
                };
                let mut body = json!({ "reply": reply });
                if let Some(m) = message.filter(|m| !m.trim().is_empty()) {
                    body["message"] = json!(m);
                }
                if let Err(e) = self
                    .core
                    .client
                    .call(
                        "POST",
                        &format!("/permission/{request_id}/reply"),
                        Some(&body),
                    )
                    .await
                {
                    restore(pending);
                    return Err(e);
                }
                (event_id.clone(), None)
            }
            Pending::Question { event_id } => {
                let q = self
                    .core
                    .log
                    .lock()
                    .get(event_id)
                    .map(|e| e.data.clone())
                    .unwrap_or(Value::Null);
                let r = match decision {
                    "cancel" | "decline" | "abort" | "deny" => {
                        self.core
                            .client
                            .call(
                                "POST",
                                &format!("/question/{request_id}/reject"),
                                Some(&json!({})),
                            )
                            .await
                    }
                    _ => {
                        let a = answers_for_opencode(&q, answers.as_ref().unwrap_or(&Value::Null));
                        self.core
                            .client
                            .call(
                                "POST",
                                &format!("/question/{request_id}/reply"),
                                Some(&json!({ "answers": a })),
                            )
                            .await
                    }
                };
                if let Err(e) = r {
                    restore(pending);
                    return Err(e);
                }
                (event_id.clone(), answers.clone())
            }
        };
        self.core
            .state
            .lock()
            .resolved
            .insert(request_id.to_string(), by.to_string());
        let decision_shown = match (&pending, decision) {
            (Pending::Question { .. }, "cancel" | "decline" | "abort" | "deny") => "cancelled",
            (Pending::Question { .. }, _) => "answer",
            (_, d) => d,
        };
        let ev = self.core.log.lock().update(&event_id, true, |e| {
            e.data["resolved"] = json!(true);
            e.data["decision"] = json!(decision_shown);
            e.data["by"] = json!(by);
            if let Some(a) = &recorded_answers {
                crate::agents::model::record_answers(&mut e.data, a);
            }
        });
        if self.core.pending.lock().is_empty() && self.core.state.lock().busy {
            self.core.set_status_row("running", None);
        }
        if decision == "abort" {
            let _ = self.interrupt().await;
        }
        Ok(json!({ "resolved": true, "event": ev }))
    }

    fn kill(&self) {
        self.core.cancel.cancel();
        if let Some((mut child, tree)) = self.core.child.lock().take() {
            if let Some(pid) = child.id() {
                crate::agents::owned_pids::unregister(pid);
            }
            tokio::spawn(async move { tree.kill(&mut child).await });
        }
        self.core.on_exit();
    }

    fn can_change_model(&self) -> bool {
        true
    }
    async fn models(&self) -> Value {
        let providers = self.core.state.lock().providers.clone();
        let providers = if providers.is_null() {
            self.core
                .client
                .call("GET", "/config/providers", None)
                .await
                .unwrap_or(Value::Null)
        } else {
            providers
        };
        super::models_from_providers(&providers)
    }
    async fn set_model(&self, model: Option<&str>) -> ApiResult<()> {
        if let Some(m) = model {
            if super::split_model(m).is_none() {
                return Err(ApiError::validation(
                    "OpenCode models are written provider/model",
                ));
            }
        }
        // Takes effect with the next message (OpenCode chooses the model per prompt).
        self.core.state.lock().model = model.map(String::from);
        Ok(())
    }
    async fn set_effort(&self, effort: Option<&str>) -> ApiResult<()> {
        if let Some(e) = effort {
            if !super::valid_variant(e) {
                return Err(ApiError::validation("invalid effort level"));
            }
        }
        self.core.state.lock().effort = effort.map(String::from);
        Ok(())
    }
    fn permission_mode(&self) -> Option<String> {
        Some(self.core.state.lock().mode.clone())
    }
    fn can_change_permission_mode(&self) -> bool {
        true
    }
    async fn set_permission_mode(&self, mode: &str) -> ApiResult<String> {
        self.core.apply_mode(mode)
    }
    async fn stop_task(&self, task_id: &str) -> ApiResult<()> {
        if !self.core.state.lock().children.contains(task_id) {
            return Err(ApiError::not_found("unknown sub-agent"));
        }
        self.core
            .client
            .call(
                "POST",
                &format!("/session/{task_id}/abort"),
                Some(&json!({})),
            )
            .await?;
        Ok(())
    }
    fn session_tools(&self) -> &'static [&'static str] {
        &[
            "commands",
            "permission_mode",
            "context_usage",
            "task_output",
            "plan",
            "mcp_status",
            "mcp_reconnect",
            "rename",
            "export",
        ]
    }
    async fn session_tool(&self, action: &str, p: &Value) -> ApiResult<Value> {
        let arg = |k: &str| -> ApiResult<String> {
            p.get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty() && v.len() <= 4000)
                .map(String::from)
                .ok_or_else(|| ApiError::validation(format!("'{k}' is required")))
        };
        match action {
            "commands" => {
                if self.core.state.lock().commands.is_empty() {
                    self.core.refresh_lists().await;
                }
                Ok(json!(self.core.commands()))
            }
            "permission_mode" => Ok(json!({ "mode": self.core.apply_mode(&arg("mode")?)? })),
            "context_usage" => Ok(self.core.context_usage()),
            "task_output" => {
                let task = arg("taskId")?;
                task_output(&self.core.log.lock(), &task)
            }
            "plan" => {
                let sid = self.core.sid()?;
                let todos = self
                    .core
                    .client
                    .call("GET", &format!("/session/{sid}/todo"), None)
                    .await
                    .unwrap_or(Value::Null);
                Ok(plan_view(
                    todos.as_array().map(Vec::as_slice).unwrap_or(&[]),
                ))
            }
            "mcp_status" => {
                let v = self.core.client.call("GET", "/mcp", None).await?;
                Ok(mcp_view(&v))
            }
            "mcp_reconnect" => {
                let server = arg("server")?;
                if !server
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
                {
                    return Err(ApiError::validation("invalid server name"));
                }
                self.core
                    .client
                    .call_with_timeout(
                        "POST",
                        &format!("/mcp/{server}/connect"),
                        Some(&json!({})),
                        Duration::from_secs(60),
                    )
                    .await?;
                Ok(json!({ "reconnected": true }))
            }
            "rename" => self.core.rename(&arg("title")?).await,
            "export" => {
                let sid = self.native_session_id().unwrap_or_else(|| "session".into());
                let text =
                    crate::redact::redact_text(&crate::agents::export_text(&self.core.log.lock()));
                let date = chrono::Local::now().format("%Y-%m-%d-%H%M%S");
                Ok(json!({ "text": text, "filename": format!("{date}-{sid}.txt") }))
            }
            _ => Err(ApiError::unavailable_capability(
                "BLOCKED",
                "OpenCode does not offer this session tool.",
            )),
        }
    }
}

/// `plan` tool reply from OpenCode's todo list.
pub fn plan_view(todos: &[Value]) -> Value {
    if todos.is_empty() {
        return json!({ "exists": false, "content": null });
    }
    let lines: Vec<String> = todos
        .iter()
        .map(|t| {
            let mark = match t.get("status").and_then(Value::as_str) {
                Some("completed") => "[x]",
                Some("in_progress") => "[~]",
                Some("cancelled") => "[-]",
                _ => "[ ]",
            };
            format!(
                "- {mark} {}",
                t.get("content").and_then(Value::as_str).unwrap_or_default()
            )
        })
        .collect();
    json!({ "exists": true, "content": crate::redact::redact_text(&lines.join("\n")) })
}

/// `GET /mcp` (`{name: {status, error?}}`) as the `mcp_status` reply; never configuration.
pub fn mcp_view(v: &Value) -> Value {
    let servers: Vec<Value> = v
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, s)| {
            json!({
                "name": name,
                "status": s.get("status").and_then(Value::as_str).unwrap_or("unknown"),
                "error": s.get("error").and_then(Value::as_str).map(crate::redact::redact_text),
            })
        })
        .collect();
    json!({ "servers": servers })
}

/// Output of one tool call (`taskId` = its call id), the stored full text when it was clipped.
pub fn task_output(lg: &SessionLog, call: &str) -> ApiResult<Value> {
    if !crate::agents::valid_agent_id(call) {
        return Err(ApiError::validation("invalid task id"));
    }
    let id = format!("res:{call}");
    let ev = lg
        .get(&id)
        .ok_or_else(|| ApiError::not_found("no output for this task"))?;
    let full = lg
        .payload(&id)
        .map(String::from)
        .or_else(|| {
            ev.data
                .get("text")
                .and_then(Value::as_str)
                .map(String::from)
        })
        .unwrap_or_default();
    let cut = full.len().saturating_sub(64 * 1024);
    let cut = (cut..=full.len())
        .find(|i| full.is_char_boundary(*i))
        .unwrap_or(full.len());
    Ok(json!({ "output": &full[cut..], "totalBytes": full.len(), "truncated": cut > 0 }))
}

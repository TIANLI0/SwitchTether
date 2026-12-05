//! SwitchTether-managed DeepSeek Harness sessions through its ACP server
//! (`dsh --profile acp`, Agent Client Protocol v1, JSON-RPC over stdio).
//!
//! SwitchTether owns the process it starts; the user's own dsh windows are never touched.
//! Control goes through ACP (`session/new` / `session/resume`, `session/prompt`,
//! `session/cancel`, `session/request_permission`). The timeline is read from the session's
//! own persisted log with the same parser as observed sessions, so a managed session looks
//! exactly like an observed one (PTC steps, sub-agents) and survives a phone reconnect.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::oneshot;

use super::DshParser;
use crate::agents::managed::{ImageAttachment, ManagedSession};
use crate::agents::model::{EventDraft, Liveness};
use crate::agents::store::SessionLog;
use crate::error::{ApiError, ApiResult};

pub struct ManagedDshOptions {
    pub dsh_bin: PathBuf,
    pub cwd: PathBuf,
    /// Existing dsh session to continue (`session/resume`).
    pub resume_session: Option<String>,
}

struct PendingPermission {
    rpc_id: Value,
    options: Vec<Value>,
    event_id: String,
}

struct State {
    image_prompts: bool,
    status: &'static str,
    liveness: Liveness,
    session_id: Option<String>,
    title: Option<String>,
    created_at_ms: i64,
    last_active_at_ms: i64,
    // dsh sends the tool details before an approval that only carries its call id.
    active_tools: HashMap<String, Value>,
}

type ReplyMap = HashMap<u64, oneshot::Sender<Result<Value, Value>>>;

struct DshPrompt {
    text: String,
    images: Vec<ImageAttachment>,
}

impl DshPrompt {
    fn content(&self) -> Vec<Value> {
        let mut blocks = Vec::new();
        if !self.text.is_empty() {
            blocks.push(json!({"type":"text","text": self.text}));
        }
        blocks.extend(self.images.iter().map(
            |image| json!({"type":"image","mimeType":image.media_type,"data":image.data_base64}),
        ));
        blocks
    }
}

pub(super) struct PendingTurnError {
    pub(super) id: String,
    pub(super) message: String,
    pub(super) sent: i64,
    pub(super) received: i64,
}

pub(super) type PendingTurnErrors = Arc<Mutex<VecDeque<PendingTurnError>>>;

pub struct ManagedDsh {
    #[allow(dead_code)]
    id: String,
    options: ManagedDshOptions,
    log: Arc<Mutex<SessionLog>>,
    stdin: Arc<tokio::sync::Mutex<Option<ChildStdin>>>,
    child: Mutex<Option<Child>>,
    pid: Option<u32>,
    next_id: Arc<AtomicU64>,
    replies: Arc<Mutex<ReplyMap>>,
    pending: Mutex<HashMap<String, PendingPermission>>,
    resolved: Mutex<HashMap<String, String>>,
    state: Arc<Mutex<State>>,
    /// Title (dsh's own: generated or renamed), model and effort read from the session log.
    meta: Arc<Mutex<super::DshMeta>>,
    /// A `session/prompt` is in flight (ACP allows one per session).
    prompting: Arc<AtomicBool>,
    /// Messages sent while a prompt is in flight; drained FIFO once each turn settles.
    queued: Arc<Mutex<VecDeque<DshPrompt>>>,
    turn_errors: PendingTurnErrors,
}

/// Tails a dsh session's persisted log into `log` (published live) while `alive()` holds,
/// waiting up to two minutes for the log to appear; one last read follows the end.
pub async fn follow_session_log(
    sid: String,
    log: Arc<Mutex<SessionLog>>,
    parser: DshParser,
    alive: impl Fn() -> bool + Send + 'static,
) {
    let started = std::time::Instant::now();
    let mut tail = loop {
        if let Some(path) = super::find_session_dir(&sid).and_then(|d| super::session_file(&d)) {
            break crate::agents::Tail::new(path, Box::new(parser));
        }
        if !alive() || started.elapsed() > Duration::from_secs(120) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    loop {
        let live = alive();
        if let Err(e) = crate::agents::tail_file(&mut tail, &log, true) {
            log::debug!("[dsh] {sid}: tail failed: {e}");
        }
        if !live {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

pub fn find_dsh_bin() -> Option<PathBuf> {
    if let Some(p) = crate::util::which("dsh") {
        return Some(p);
    }
    let home = dirs::home_dir()?;
    let candidates = if cfg!(windows) {
        vec![
            home.join(".bun").join("bin").join("dsh.exe"),
            home.join("AppData")
                .join("Roaming")
                .join("npm")
                .join("dsh.cmd"),
        ]
    } else {
        vec![
            home.join(".bun").join("bin").join("dsh"),
            home.join(".local").join("bin").join("dsh"),
            PathBuf::from("/opt/homebrew/bin/dsh"),
            PathBuf::from("/usr/local/bin/dsh"),
        ]
    };
    candidates.into_iter().find(|p| p.is_file())
}

/// ACP permission option for a SwitchTether decision (`allow`, `allow_session`, `deny`).
pub(crate) fn option_for(options: &[Value], decision: &str) -> Option<String> {
    let kind = match decision {
        "allow" | "answer" => "allow_once",
        "allow_session" => "allow_always",
        "deny" => "reject_once",
        _ => return None,
    };
    options.iter().filter(|o| o["kind"] == kind).find_map(|o| {
        o["optionId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    })
}

/// SwitchTether approval options from the ACP ones.
pub(crate) fn approval_options(options: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    if option_for(options, "allow").is_some() {
        out.push(json!({ "id": "allow", "label": "Allow" }));
    }
    if option_for(options, "allow_session").is_some() {
        out.push(json!({ "id": "allow_session", "label": "Always allow" }));
    }
    out.push(json!({ "id": "deny", "label": "Deny" }));
    out
}

impl ManagedDsh {
    pub async fn spawn(
        id: String,
        options: ManagedDshOptions,
        log: Arc<Mutex<SessionLog>>,
    ) -> anyhow::Result<Arc<Self>> {
        let mut cmd = Command::new(&options.dsh_bin);
        if let Some(path) = crate::util::child_path() {
            cmd.env("PATH", path);
        }
        cmd.args(["--profile", "acp"])
            .current_dir(&options.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            cmd.creation_flags(0x0800_0000);
        }
        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("no stdout"))?;
        let now = crate::util::now_ms();
        let me = Arc::new(Self {
            id,
            pid: child.id(),
            options,
            log,
            stdin: Arc::new(tokio::sync::Mutex::new(stdin)),
            child: Mutex::new(Some(child)),
            next_id: Arc::new(AtomicU64::new(1)),
            replies: Arc::new(Mutex::new(HashMap::new())),
            pending: Mutex::new(HashMap::new()),
            resolved: Mutex::new(HashMap::new()),
            state: Arc::new(Mutex::new(State {
                image_prompts: false,
                status: "idle",
                liveness: Liveness::Live,
                session_id: None,
                title: None,
                created_at_ms: now,
                last_active_at_ms: now,
                active_tools: HashMap::new(),
            })),
            meta: Arc::new(Mutex::new(super::DshMeta::default())),
            prompting: Arc::new(AtomicBool::new(false)),
            queued: Arc::new(Mutex::new(VecDeque::new())),
            turn_errors: Default::default(),
        });
        let reader = me.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    reader.on_message(v).await;
                }
            }
            reader.on_exit();
        });

        let init = me
            .request(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false }, "terminal": false },
                    "clientInfo": { "name": "switchtether", "title": "SwitchTether", "version": env!("CARGO_PKG_VERSION") },
                }),
                Duration::from_secs(60),
            )
            .await;
        match init {
            Ok(result) => {
                me.state.lock().image_prompts = result
                    .pointer("/agentCapabilities/promptCapabilities/image")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            }
            Err(e) => {
                me.kill();
                anyhow::bail!("dsh ACP server did not initialize: {e}");
            }
        }
        let cwd = me.options.cwd.to_string_lossy().to_string();
        let opened = match &me.options.resume_session {
            Some(sid) => me
                .request(
                    "session/resume",
                    json!({ "sessionId": sid, "cwd": cwd, "mcpServers": [] }),
                    Duration::from_secs(60),
                )
                .await
                .map(|_| sid.clone()),
            None => me
                .request(
                    "session/new",
                    json!({ "cwd": cwd, "mcpServers": [] }),
                    Duration::from_secs(60),
                )
                .await
                .and_then(|r| {
                    r.get("sessionId")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .ok_or_else(|| json!({ "message": "no sessionId" }))
                }),
        };
        let sid = match opened {
            Ok(s) => s,
            Err(e) => {
                me.kill();
                anyhow::bail!("dsh could not open the session: {e}");
            }
        };
        me.state.lock().session_id = Some(sid.clone());
        let state = me.state.clone();
        tokio::spawn(follow_session_log(
            sid,
            me.log.clone(),
            DshParser {
                acp_errors: Some(me.turn_errors.clone()),
                ..DshParser::controlled(me.meta.clone())
            },
            move || state.lock().liveness == Liveness::Live,
        ));
        Ok(me)
    }

    async fn write_line(&self, v: &Value) -> ApiResult<()> {
        let mut g = self.stdin.lock().await;
        let w = g
            .as_mut()
            .ok_or_else(|| ApiError::conflict("the dsh process has exited"))?;
        let mut line = serde_json::to_vec(v).map_err(|e| ApiError::internal("encode", e))?;
        line.push(b'\n');
        w.write_all(&line)
            .await
            .map_err(|e| ApiError::internal("write to dsh", e))?;
        w.flush()
            .await
            .map_err(|e| ApiError::internal("write to dsh", e))
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.replies.lock().insert(id, tx);
        if let Err(e) = self
            .write_line(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await
        {
            self.replies.lock().remove(&id);
            return Err(json!({ "message": e.message }));
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(json!({ "message": "dsh process exited" })),
            Err(_) => {
                self.replies.lock().remove(&id);
                Err(json!({ "message": format!("{method} timed out") }))
            }
        }
    }

    async fn on_message(&self, v: Value) {
        let method = v.get("method").and_then(Value::as_str).map(str::to_string);
        let id = v.get("id").cloned();
        match (method, id) {
            // Reply to one of our requests.
            (None, Some(id)) => {
                if let Some(n) = id.as_u64() {
                    if let Some(tx) = self.replies.lock().remove(&n) {
                        let r = match v.get("error") {
                            Some(e) => Err(e.clone()),
                            None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
                        };
                        let _ = tx.send(r);
                    }
                }
            }
            // Request from the agent.
            (Some(m), Some(id)) => {
                if m == "session/request_permission" {
                    self.on_permission(id, v.get("params").cloned().unwrap_or(Value::Null));
                } else {
                    // We advertised no client file system / terminal: refuse anything else.
                    let _ = self
                        .write_line(&json!({ "jsonrpc": "2.0", "id": id,
                            "error": { "code": -32601, "message": "not supported by SwitchTether" } }))
                        .await;
                }
            }
            // Notification.
            (Some(m), None) => {
                if m == "session/update" {
                    let mut st = self.state.lock();
                    st.last_active_at_ms = crate::util::now_ms();
                    let update = &v["params"]["update"];
                    if let Some(call) = update["toolCallId"].as_str() {
                        match update["sessionUpdate"].as_str() {
                            Some("tool_call") => {
                                st.active_tools.insert(call.to_owned(), update.clone());
                            }
                            Some("tool_call_update")
                                if matches!(
                                    update["status"].as_str(),
                                    Some("completed" | "failed")
                                ) =>
                            {
                                st.active_tools.remove(call);
                            }
                            _ => {}
                        }
                    }
                }
            }
            (None, None) => {}
        }
    }

    fn on_permission(&self, rpc_id: Value, p: Value) {
        let options: Vec<Value> = p
            .get("options")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let tool = &p["toolCall"];
        let cached = tool["toolCallId"]
            .as_str()
            .and_then(|id| self.state.lock().active_tools.get(id).cloned())
            .unwrap_or(Value::Null);
        let rid = format!(
            "dsh-perm-{}",
            rpc_id
                .as_u64()
                .map(|n| n.to_string())
                .unwrap_or_else(|| rpc_id.to_string())
        );
        let d = Self::permission_card(&rid, &self.options.cwd, tool, &cached, &options);
        self.pending.lock().insert(
            rid,
            PendingPermission {
                rpc_id,
                options,
                event_id: d.id.clone(),
            },
        );
        self.state.lock().status = "waiting";
        self.log.lock().upsert(d, true);
    }

    fn permission_card(
        rid: &str,
        cwd: &std::path::Path,
        tool: &Value,
        cached: &Value,
        options: &[Value],
    ) -> EventDraft {
        let name = tool["title"].as_str().or_else(|| cached["title"].as_str());
        let kind = match (
            tool["kind"].as_str().or_else(|| cached["kind"].as_str()),
            super::tool_category_of(name.unwrap_or("")),
        ) {
            (Some("execute"), _) | (_, "shell") => "command",
            (Some("edit" | "delete" | "move"), _) | (_, "edit" | "write") => "file_change",
            (Some("fetch"), _) | (_, "web") => "network",
            _ => "tool",
        };
        let input = super::parse_args(
            tool.get("rawInput")
                .or_else(|| cached.get("rawInput"))
                .unwrap_or(&Value::Null),
        );
        let title = name
            .map(|n| crate::redact::redact_text(&super::tool_title(n, &input)))
            .unwrap_or_else(|| "Permission request".into());
        let mut d = EventDraft::new(
            format!("perm:{rid}"),
            "approval_request",
            crate::util::now_rfc3339(),
            json!({
                "requestId": rid, "kind": kind, "title": title,
                "toolName": name.map(crate::redact::redact_text), "command": input.get("command"),
                "cwd": cwd.to_string_lossy(), "input": input,
                "options": approval_options(options), "resolved": false,
                "toolUseId": tool.get("toolCallId"),
            }),
        );
        d.parent_id = tool
            .get("toolCallId")
            .and_then(Value::as_str)
            .map(|c| format!("tc:{c}"));
        d
    }

    fn on_exit(&self) {
        {
            let mut st = self.state.lock();
            st.liveness = Liveness::Ended;
            st.status = "completed";
        }
        self.prompting.store(false, Ordering::SeqCst);
        self.queued.lock().clear();
        for (_, tx) in self.replies.lock().drain() {
            let _ = tx.send(Err(json!({ "message": "process exited" })));
        }
        let pending: Vec<(String, PendingPermission)> = self.pending.lock().drain().collect();
        for (rid, p) in pending {
            self.resolved.lock().insert(rid, "agent".into());
            self.log.lock().update(&p.event_id, true, |e| {
                e.data["resolved"] = json!(true);
                e.data["decision"] = json!("cancelled");
                e.data["by"] = json!("agent");
            });
        }
    }
}

fn prompt_error(log: &Mutex<SessionLog>, message: &str) {
    log.lock().upsert(
        EventDraft::new(
            format!("dsh-error:{}", crate::util::new_id()),
            "error",
            crate::util::now_rfc3339(),
            json!({ "message": crate::redact::redact_text(message) }),
        ),
        true,
    );
}

fn acp_prompt_error(
    log: Arc<Mutex<SessionLog>>,
    pending: PendingTurnErrors,
    error: Value,
    sent: i64,
    after: u64,
) {
    let detail = error["data"]
        .as_str()
        .or_else(|| error["message"].as_str())
        .unwrap_or("the prompt failed");
    let Some(reason) = detail
        .strip_prefix("Internal error: ")
        .unwrap_or(detail)
        .strip_prefix("turn failed: ")
    else {
        prompt_error(&log, detail);
        return;
    };
    let received = crate::util::now_ms();
    let message = crate::redact::redact_text(reason);
    tokio::spawn(async move {
        // Give the durable rows their original order. A delayed log still replaces the RPC
        // fallback by id, and an unrecorded transport failure remains visible.
        tokio::time::sleep(Duration::from_millis(600)).await;
        let mut log = log.lock();
        let found = log.iter().any(|e| {
            e.seq > after
                && e.kind == "error"
                && e.id.starts_with("turn-end:")
                && e.data["message"] == message
                && chrono::DateTime::parse_from_rfc3339(&e.ts)
                    .is_ok_and(|t| (sent..=received).contains(&t.timestamp_millis()))
        });
        if !found {
            let id = format!("dsh-error:{}", crate::util::new_id());
            let mut errors = pending.lock();
            if errors.len() >= 128 {
                errors.pop_front();
            }
            errors.push_back(PendingTurnError {
                id: id.clone(),
                message: message.clone(),
                sent,
                received,
            });
            log.upsert(
                EventDraft::new(
                    id,
                    "error",
                    crate::util::ms_to_rfc3339(received),
                    json!({"message":message}),
                ),
                true,
            );
        }
    });
}

async fn write_dsh_prompt(
    stdin: &tokio::sync::Mutex<Option<ChildStdin>>,
    next_id: &AtomicU64,
    replies: &Mutex<ReplyMap>,
    state: &Mutex<State>,
    sid: &str,
    prompt: &DshPrompt,
) -> ApiResult<oneshot::Receiver<Result<Value, Value>>> {
    {
        let mut st = state.lock();
        // Title from the user's own words, never from the attachment path block.
        let own = crate::agents::attachments::split(&prompt.text)
            .map_or_else(|| prompt.text.clone(), |(t, _)| t);
        if st.title.is_none() && !own.trim().is_empty() {
            st.title = Some(own.chars().take(80).collect());
        }
        st.status = "busy";
        st.last_active_at_ms = crate::util::now_ms();
    }
    let id = next_id.fetch_add(1, Ordering::SeqCst);
    let (tx, rx) = oneshot::channel();
    replies.lock().insert(id, tx);
    let payload = json!({
        "jsonrpc": "2.0", "id": id, "method": "session/prompt",
        "params": { "sessionId": sid, "prompt": prompt.content() },
    });
    let write_res = async {
        let mut g = stdin.lock().await;
        let w = g
            .as_mut()
            .ok_or_else(|| ApiError::conflict("the dsh process has exited"))?;
        let mut line = serde_json::to_vec(&payload).map_err(|e| ApiError::internal("encode", e))?;
        line.push(b'\n');
        w.write_all(&line)
            .await
            .map_err(|e| ApiError::internal("write to dsh", e))?;
        w.flush()
            .await
            .map_err(|e| ApiError::internal("write to dsh", e))
    }
    .await;
    if let Err(e) = write_res {
        replies.lock().remove(&id);
        return Err(e);
    }
    Ok(rx)
}

#[async_trait]
impl ManagedSession for ManagedDsh {
    fn agent(&self) -> &'static str {
        "dsh"
    }
    fn log(&self) -> Arc<Mutex<SessionLog>> {
        self.log.clone()
    }
    fn cwd(&self) -> PathBuf {
        self.options.cwd.clone()
    }
    fn native_session_id(&self) -> Option<String> {
        self.state.lock().session_id.clone()
    }
    fn pid(&self) -> Option<u32> {
        self.pid
    }
    fn status(&self) -> &'static str {
        let (live, fallback) = {
            let st = self.state.lock();
            (st.liveness == Liveness::Live, st.status)
        };
        if !live {
            return fallback;
        }
        if !self.pending.lock().is_empty() {
            return "waiting";
        }
        // Busy while our prompt is in flight or the log shows an open turn. A `session/update`
        // that arrives after a cancel no longer leaves the session marked busy.
        if self.prompting.load(Ordering::SeqCst) || super::log_turn_running(&self.log) {
            "busy"
        } else {
            "idle"
        }
    }
    fn liveness(&self) -> Liveness {
        self.state.lock().liveness
    }
    fn created_at_ms(&self) -> i64 {
        self.state.lock().created_at_ms
    }
    fn last_active_at_ms(&self) -> i64 {
        self.state.lock().last_active_at_ms
    }
    fn model(&self) -> Option<String> {
        self.meta.lock().model.clone()
    }
    fn effort(&self) -> Option<String> {
        self.meta.lock().effort.clone()
    }
    /// dsh's own title once it named the session, else the first prompt sent from the phone.
    fn title(&self) -> Option<String> {
        let own = self.meta.lock().title.clone();
        own.or_else(|| self.state.lock().title.clone())
    }
    fn has_pending_requests(&self) -> bool {
        !self.pending.lock().is_empty()
    }

    async fn send_message(&self, text: &str) -> ApiResult<()> {
        self.send_message_with_images(text, &[]).await
    }

    fn supports_images(&self) -> bool {
        self.state.lock().image_prompts
    }

    async fn send_message_with_images(
        &self,
        text: &str,
        images: &[ImageAttachment],
    ) -> ApiResult<()> {
        if !images.is_empty() && !self.supports_images() {
            return Err(ApiError::unavailable_capability(
                "BLOCKED",
                "This dsh session does not support image input.",
            ));
        }
        let prompt = DshPrompt {
            text: text.to_owned(),
            images: images.to_vec(),
        };
        // ACP allows one `session/prompt` in flight at a time. Queue mid-turn messages FIFO
        // so sending while DeepSeek Harness is busy succeeds and runs as soon as the turn settles.
        let sid = {
            let mut q = self.queued.lock();
            let st = self.state.lock();
            if st.liveness != Liveness::Live {
                return Err(ApiError::conflict("the dsh process has exited"));
            }
            let sid = st
                .session_id
                .as_ref()
                .ok_or_else(|| ApiError::conflict("the dsh session is not open yet"))?;
            if self.prompting.swap(true, Ordering::SeqCst) {
                if q.len() >= 16 {
                    return Err(ApiError::conflict(
                        "Too many messages queued for DeepSeek Harness; wait for the current turn to finish",
                    ));
                }
                q.push_back(prompt);
                return Ok(());
            }
            sid.clone()
        };
        let mut sent = crate::util::now_ms();
        let mut after = self.log.lock().last_seq();
        let (mut reply, accepted) = match write_dsh_prompt(
            &self.stdin,
            &self.next_id,
            &self.replies,
            &self.state,
            &sid,
            &prompt,
        )
        .await
        {
            Ok(rx) => (Some(rx), Ok(())),
            Err(e) => (None, Err(e)),
        };
        // The prompt settles when the whole turn (and its sub-agents) is done; the phone's request
        // returns as soon as it is accepted.
        let state = self.state.clone();
        let prompting = self.prompting.clone();
        let log = self.log.clone();
        let stdin = self.stdin.clone();
        let next_id = self.next_id.clone();
        let replies = self.replies.clone();
        let queued = self.queued.clone();
        let turn_errors = self.turn_errors.clone();
        tokio::spawn(async move {
            loop {
                if let Some(rx) = reply.take() {
                    if let Ok(Err(e)) = rx.await {
                        acp_prompt_error(log.clone(), turn_errors.clone(), e, sent, after);
                    }
                }
                let next_prompt = {
                    let mut q = queued.lock();
                    let mut st = state.lock();
                    st.active_tools.clear();
                    if st.liveness != Liveness::Live {
                        q.clear();
                        prompting.store(false, Ordering::SeqCst);
                        break;
                    }
                    if let Some(next) = q.pop_front() {
                        next
                    } else {
                        // Release ownership while holding the sender's queue lock. A concurrent
                        // send must either be consumed here or start its own prompt.
                        st.status = "idle";
                        st.last_active_at_ms = crate::util::now_ms();
                        drop(st);
                        prompting.store(false, Ordering::SeqCst);
                        if !super::log_turn_running(&log) {
                            log.lock().upsert(
                                EventDraft::new(
                                    super::ROLLING_STATUS_ID,
                                    "status",
                                    crate::util::now_rfc3339(),
                                    json!({ "state": "idle" }),
                                ),
                                true,
                            );
                        }
                        break;
                    }
                };
                sent = crate::util::now_ms();
                after = log.lock().last_seq();
                match write_dsh_prompt(&stdin, &next_id, &replies, &state, &sid, &next_prompt).await
                {
                    Ok(rx) => reply = Some(rx),
                    Err(e) => prompt_error(&log, &e.message),
                }
            }
        });
        accepted
    }

    async fn interrupt(&self) -> ApiResult<()> {
        self.queued.lock().clear();
        let sid = self
            .state
            .lock()
            .session_id
            .clone()
            .ok_or_else(|| ApiError::conflict("the dsh session is not open yet"))?;
        self.write_line(&json!({ "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": sid } }))
            .await
    }

    async fn respond(
        &self,
        request_id: &str,
        decision: &str,
        _message: Option<String>,
        _updated_input: Option<Value>,
        _answers: Option<Value>,
        by: &str,
    ) -> ApiResult<Value> {
        let pending = {
            let mut p = self.pending.lock();
            match p.remove(request_id) {
                Some(x) => x,
                None => {
                    let by = self.resolved.lock().get(request_id).cloned();
                    return Err(match by {
                        Some(b) => ApiError::conflict("this request was already answered")
                            .with_details(json!({ "resolvedBy": b })),
                        None => ApiError::not_found("no such pending request"),
                    });
                }
            }
        };
        let outcome = match decision {
            "abort" | "cancel" => json!({ "outcome": "cancelled" }),
            "deny" if option_for(&pending.options, "deny").is_none() => {
                json!({ "outcome": "cancelled" })
            }
            d => match option_for(&pending.options, d) {
                Some(option_id) => json!({ "outcome": "selected", "optionId": option_id }),
                None => {
                    self.pending.lock().insert(request_id.to_string(), pending);
                    return Err(ApiError::validation(format!("unknown decision '{d}'")));
                }
            },
        };
        if let Err(e) = self.write_line(
            &json!({ "jsonrpc": "2.0", "id": pending.rpc_id, "result": { "outcome": outcome } }),
        )
        .await {
            let mut open = self.pending.lock();
            if self.state.lock().liveness == Liveness::Live {
                open.insert(request_id.to_owned(), pending);
            } else {
                self.log.lock().update(&pending.event_id, true, |e| {
                    e.data["resolved"] = json!(true);
                    e.data["decision"] = json!("cancelled");
                    e.data["by"] = json!("agent");
                });
                self.resolved.lock().insert(request_id.to_owned(), "agent".into());
            }
            return Err(e);
        }
        self.resolved
            .lock()
            .insert(request_id.to_string(), by.to_string());
        let ev = self.log.lock().update(&pending.event_id, true, |e| {
            e.data["resolved"] = json!(true);
            e.data["decision"] = json!(decision);
            e.data["by"] = json!(by);
        });
        if self.pending.lock().is_empty() {
            let mut st = self.state.lock();
            if st.liveness == Liveness::Live {
                st.status = "busy";
            }
        }
        if decision == "abort" {
            let _ = self.interrupt().await;
        }
        Ok(json!({ "resolved": true, "event": ev }))
    }

    fn kill(&self) {
        if let Some(mut c) = self.child.lock().take() {
            let _ = c.start_kill();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_only_prompts_and_saved_image_refs_remain_visible() {
        let image = ImageAttachment {
            name: None,
            media_type: "image/png".into(),
            data_base64: "bytes".into(),
        };
        let prompt = DshPrompt {
            text: String::new(),
            images: vec![image],
        };
        assert_eq!(
            prompt.content(),
            vec![json!({"type":"image","mimeType":"image/png","data":"bytes"})]
        );
        let mut parser = DshParser::new();
        let saved = parser.feed(&json!({"type":"user/message","data":{"source":{"kind":"user"},"id":"image-only","content":[{"type":"image","attachment":{"attachmentId":"private-ref","mediaType":"image/png"}}]}}));
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].kind, "user_message");
        assert_eq!(saved[0].data["images"], 1);
        assert!(parser.title.is_none());
        assert!(!saved[0].data.to_string().contains("private-ref"));
    }

    #[tokio::test(start_paused = true)]
    async fn acp_and_durable_turn_errors_converge_in_either_order() {
        for durable_first in [false, true] {
            let log = Arc::new(Mutex::new(SessionLog::new("dsh:test", None)));
            let pending = PendingTurnErrors::default();
            let mut parser = DshParser {
                acp_errors: Some(pending.clone()),
                ..Default::default()
            };
            let time = crate::util::now_ms();
            let record = json!({"type":"turn/end","seq":8,"time":time,"data":{"turn":1,"reason":{"kind":"error","error":{"message":"Provider unavailable","code":"API"}}}});
            let mut replay = || {
                for event in parser.feed(&record) {
                    log.lock().upsert(event, false);
                }
            };
            if durable_first {
                replay();
            }
            acp_prompt_error(
                log.clone(),
                pending.clone(),
                json!({"code":-32603,"message":"Internal error: turn failed: Provider unavailable"}),
                time - 1,
                0,
            );
            tokio::task::yield_now().await;
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::task::yield_now().await;
            if !durable_first {
                replay();
            }
            let stored = log.lock();
            assert_eq!(stored.iter().filter(|e| e.kind == "error").count(), 1);
            assert_eq!(
                stored.iter().find(|e| e.kind == "error").unwrap().data["code"],
                "API"
            );
            assert!(pending.lock().is_empty());
        }
    }

    #[test]
    fn id_only_acp_permission_uses_the_advertised_call_and_exact_scope() {
        let options = [
            json!({"kind":"allow_once","optionId":"allow-once"}),
            json!({"kind":"reject_once","optionId":"reject"}),
        ];
        let cached = json!({"sessionUpdate":"tool_call","kind":"other","title":"pwsh","toolCallId":"c1","rawInput":{"command":"echo API_KEY=secret","token":"private"}});
        let card = ManagedDsh::permission_card(
            "r",
            std::path::Path::new("."),
            &json!({"toolCallId":"c1"}),
            &cached,
            &options,
        );
        assert_eq!(card.parent_id.as_deref(), Some("tc:c1"));
        assert_eq!(card.data["kind"], "command");
        assert_eq!(card.data["command"], "echo [REDACTED]");
        assert_eq!(card.data["title"], card.data["command"]);
        assert!(!card.data.to_string().contains("private"));
        assert_eq!(card.data["options"].as_array().unwrap().len(), 2);
        assert_eq!(option_for(&options, "allow").as_deref(), Some("allow-once"));
        assert_eq!(option_for(&options, "allow_session"), None);
        let remember = [json!({"kind":"allow_always","optionId":"remember"})];
        assert_eq!(option_for(&remember, "allow"), None);
        assert_eq!(option_for(&remember, "deny"), None);
        assert_eq!(
            option_for(&remember, "allow_session").as_deref(),
            Some("remember")
        );
    }
}

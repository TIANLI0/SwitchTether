//! A Claude Code / Codex TUI running in the user's own terminal window,
//! started through `st-claude` / `st-codex` (switchtether-shim `tty`).
//!
//! The screen is mirrored as an external terminal (see `terminal`), so the
//! phone sees and drives exactly the same TUI as the person at the computer.
//! The conversation itself is read from the agent's transcript once the
//! session id is known. Messages are typed into the TUI; approvals are answered
//! on the mirrored terminal screen (the TUI menus are not a stable API).
//!
//! OpenCode (`st-opencode`) is the exception: its TUI runs OpenCode's own HTTP server, which the
//! shim binds to 127.0.0.1 with a random password and reports. Once the conversation is known,
//! messages, approvals, questions, interrupt, model and mode go through that server's API
//! ([`super::opencode::managed::ManagedOpenCode`] attached to it), and the TUI shows them too.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{json, Value};

use super::managed::ManagedSession;
use super::model::{EventDraft, Liveness};
use super::store::SessionLog;
use super::Tail;
use crate::error::{ApiError, ApiResult};
use crate::terminal::Terminal;

struct State {
    liveness: Liveness,
    status: String,
    waiting_for: Option<String>,
    native_id: Option<String>,
    verified_native_id: bool,
    title: Option<String>,
    last_active_at_ms: i64,
}

pub struct AttachedTty {
    pub id: String,
    agent: &'static str,
    cwd: PathBuf,
    /// Process id of the agent inside the shim's PTY (for session matching).
    pub pid: Option<u32>,
    created_at_ms: i64,
    log: Arc<Mutex<SessionLog>>,
    term: Arc<Terminal>,
    state: Mutex<State>,
    pub(super) tail: Mutex<Option<Tail>>,
    /// `st-opencode`: the TUI's own server, as the shim reported it.
    oc_server: Mutex<Option<super::opencode::http::OcClient>>,
    /// `st-opencode`: control of the conversation through that server.
    oc: Mutex<Option<Arc<super::opencode::managed::ManagedOpenCode>>>,
    /// `st-opencode` without a server: the conversation's rows in OpenCode's database.
    pub(super) oc_tail: Mutex<Option<super::opencode::db::OcTail>>,
}

impl AttachedTty {
    pub fn new(
        id: String,
        agent: &'static str,
        cwd: PathBuf,
        pid: Option<u32>,
        log: Arc<Mutex<SessionLog>>,
        term: Arc<Terminal>,
    ) -> Arc<Self> {
        let now = crate::util::now_ms();
        log.lock().upsert(
            EventDraft::new(
                "tty:attached",
                "system",
                crate::util::now_rfc3339(),
                json!({
                    "subtype": "attached",
                    "text": "Mirrored from a terminal window on the computer. Open the terminal view to answer prompts.",
                    "terminalId": term.id,
                }),
            ),
            false,
        );
        Arc::new(Self {
            id,
            agent,
            cwd,
            pid,
            created_at_ms: now,
            log,
            term,
            state: Mutex::new(State {
                liveness: Liveness::Live,
                status: "running".into(),
                waiting_for: None,
                native_id: None,
                verified_native_id: false,
                title: None,
                last_active_at_ms: now,
            }),
            tail: Mutex::new(None),
            oc_server: Mutex::new(None),
            oc: Mutex::new(None),
            oc_tail: Mutex::new(None),
        })
    }

    /// `st-opencode`: where the TUI's server listens (from the shim's hello).
    pub fn set_oc_server(&self, client: super::opencode::http::OcClient) {
        *self.oc_server.lock() = Some(client);
    }

    pub fn oc_server(&self) -> Option<super::opencode::http::OcClient> {
        self.oc_server.lock().clone()
    }

    /// The conversation is controlled through the TUI's server from now on.
    pub fn set_oc_control(&self, m: Arc<super::opencode::managed::ManagedOpenCode>) {
        self.log.lock().upsert(
            EventDraft::new(
                "tty:attached",
                "system",
                crate::util::now_rfc3339(),
                json!({
                    "subtype": "attached",
                    "text": "Mirrored from an OpenCode terminal window on the computer (st-opencode). Messages, approvals and questions from the phone go to OpenCode itself and show in the terminal too.",
                    "terminalId": self.term.id,
                }),
            ),
            true,
        );
        *self.oc.lock() = Some(m);
    }

    pub fn oc_control(&self) -> Option<Arc<super::opencode::managed::ManagedOpenCode>> {
        self.oc.lock().clone()
    }

    /// Without a server: read what changed in OpenCode's database.
    pub(super) fn poll_oc(&self, db: &super::opencode::db::OcDb) {
        if let Some(t) = self.oc_tail.lock().as_mut() {
            let mut lg = self.log.lock();
            if let Err(e) = t.poll(db, &mut lg, true) {
                log::debug!("[agents] tty opencode tail error: {e}");
            }
        }
    }

    pub fn needs_native_id(&self) -> bool {
        let st = self.state.lock();
        st.native_id.is_none() && st.liveness == Liveness::Live
    }

    pub(super) fn set_native(
        &self,
        native: String,
        title: Option<String>,
        tail: Option<Tail>,
        verified: bool,
    ) {
        let mut st = self.state.lock();
        st.native_id = Some(native);
        st.verified_native_id = verified;
        if st.title.is_none() {
            st.title = title;
        }
        *self.tail.lock() = tail;
    }

    pub(super) fn verify_native(&self, native: &str) {
        let mut st = self.state.lock();
        if st.native_id.as_deref() == Some(native) {
            st.verified_native_id = true;
        }
    }

    pub fn update_live(&self, status: Option<String>, waiting_for: Option<String>) {
        let mut st = self.state.lock();
        if let Some(s) = status {
            st.status = s;
        }
        st.waiting_for = waiting_for;
        st.last_active_at_ms = crate::util::now_ms();
    }

    pub fn waiting_for(&self) -> Option<String> {
        self.state.lock().waiting_for.clone()
    }

    pub fn mark_ended(&self) {
        let mut st = self.state.lock();
        st.liveness = Liveness::Ended;
        st.status = "completed".into();
        st.waiting_for = None;
    }

    pub fn tail_now(&self) {
        let mut t = self.tail.lock();
        if let Some(t) = t.as_mut() {
            if let Err(e) = super::tail_file(t, &self.log, true) {
                log::debug!("[agents] tty tail error: {e}");
            }
        }
    }

    fn type_text(&self, bytes: &[u8]) -> ApiResult<()> {
        self.term
            .write_input(bytes)
            .map_err(|_| ApiError::conflict("the terminal window has closed"))
    }
}

#[async_trait]
impl ManagedSession for AttachedTty {
    fn agent(&self) -> &'static str {
        self.agent
    }
    fn log(&self) -> Arc<Mutex<SessionLog>> {
        self.log.clone()
    }
    fn cwd(&self) -> PathBuf {
        self.cwd.clone()
    }
    fn native_session_id(&self) -> Option<String> {
        self.state.lock().native_id.clone()
    }
    fn resume_id(&self) -> Option<String> {
        let st = self.state.lock();
        // A cwd/time match is useful for observation, but it may refer to another conversation.
        st.native_id.clone().filter(|_| st.verified_native_id)
    }
    fn status(&self) -> &'static str {
        if let Some(m) = self
            .oc_control()
            .filter(|_| self.liveness() == Liveness::Live)
        {
            return m.status();
        }
        match self.state.lock().status.as_str() {
            "busy" => "busy",
            "idle" => "idle",
            "waiting" => "waiting",
            "completed" => "completed",
            _ => "running",
        }
    }
    fn liveness(&self) -> Liveness {
        self.state.lock().liveness
    }
    fn created_at_ms(&self) -> i64 {
        self.created_at_ms
    }
    fn last_active_at_ms(&self) -> i64 {
        self.state.lock().last_active_at_ms
    }
    fn model(&self) -> Option<String> {
        self.oc_control().and_then(|m| m.model())
    }
    fn effort(&self) -> Option<String> {
        self.oc_control().and_then(|m| m.effort())
    }
    fn title(&self) -> Option<String> {
        self.oc_control()
            .and_then(|m| m.title())
            .or_else(|| self.state.lock().title.clone())
    }
    fn has_pending_requests(&self) -> bool {
        if let Some(m) = self.oc_control() {
            return m.has_pending_requests();
        }
        self.state.lock().waiting_for.is_some()
    }
    fn supports_images(&self) -> bool {
        self.oc_control().is_some()
    }
    async fn send_message_with_images(
        &self,
        text: &str,
        images: &[super::managed::ImageAttachment],
    ) -> ApiResult<()> {
        if let Some(m) = self
            .oc_control()
            .filter(|_| self.liveness() == Liveness::Live)
        {
            return m.send_message_with_images(text, images).await;
        }
        if !images.is_empty() {
            return Err(ApiError::unavailable_capability(
                "BLOCKED",
                "This session does not support image input.",
            ));
        }
        self.send_message(text).await
    }
    async fn send_message(&self, text: &str) -> ApiResult<()> {
        if self.liveness() != Liveness::Live {
            return Err(ApiError::conflict("the terminal window has closed"));
        }
        if let Some(m) = self.oc_control() {
            return m.send_message(text).await;
        }
        // `!cmd` runs a shell command directly in the TUI; shell access from
        // the phone must go through the step-up gated terminal view instead.
        if text.trim_start().starts_with('!') {
            return Err(ApiError::validation(
                "Shell commands (!…) can only be typed in the terminal view.",
            ));
        }
        // Bracketed paste keeps multi-line text as one prompt; Enter submits.
        let mut paste = b"\x1b[200~".to_vec();
        paste.extend_from_slice(text.replace("\r\n", "\n").as_bytes());
        paste.extend_from_slice(b"\x1b[201~");
        self.type_text(&paste)?;
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        self.type_text(b"\r")
    }
    async fn interrupt(&self) -> ApiResult<()> {
        if let Some(m) = self.oc_control() {
            return m.interrupt().await;
        }
        // Esc stops the running turn in both Claude Code and Codex TUIs.
        self.type_text(b"\x1b")
    }
    async fn respond(
        &self,
        request_id: &str,
        decision: &str,
        message: Option<String>,
        updated_input: Option<Value>,
        answers: Option<Value>,
        by: &str,
    ) -> ApiResult<Value> {
        if let Some(m) = self.oc_control() {
            return m
                .respond(request_id, decision, message, updated_input, answers, by)
                .await;
        }
        Err(ApiError::unavailable_capability(
            "PARTIAL",
            "This session runs in a terminal window: answer the prompt in the terminal view.",
        )
        .with_details(json!({ "terminalId": self.term.id })))
    }
    fn kill(&self) {
        // Never kill a process the user started.
    }
    fn origin(&self) -> &'static str {
        "cli"
    }
    fn terminal_id(&self) -> Option<String> {
        Some(self.term.id.clone())
    }
    fn can_change_model(&self) -> bool {
        self.oc_control().is_some()
    }
    async fn models(&self) -> Value {
        match self.oc_control() {
            Some(m) => m.models().await,
            None => Value::Null,
        }
    }
    async fn set_model(&self, model: Option<&str>) -> ApiResult<()> {
        match self.oc_control() {
            Some(m) => m.set_model(model).await,
            None => Err(ApiError::unavailable_capability(
                "BLOCKED",
                super::ATTACHED_MODEL_REASON,
            )),
        }
    }
    async fn set_effort(&self, effort: Option<&str>) -> ApiResult<()> {
        match self.oc_control() {
            Some(m) => m.set_effort(effort).await,
            None => Err(ApiError::unavailable_capability(
                "BLOCKED",
                super::ATTACHED_MODEL_REASON,
            )),
        }
    }
    fn permission_mode(&self) -> Option<String> {
        self.oc_control().and_then(|m| m.permission_mode())
    }
    fn can_change_permission_mode(&self) -> bool {
        self.oc_control().is_some()
    }
    async fn set_permission_mode(&self, mode: &str) -> ApiResult<String> {
        match self.oc_control() {
            Some(m) => m.set_permission_mode(mode).await,
            None => Err(ApiError::unavailable_capability(
                "BLOCKED",
                "This session cannot change its permission mode from the phone.",
            )),
        }
    }
    fn session_tools(&self) -> &'static [&'static str] {
        if self.oc_control().is_some() {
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
        } else {
            &[]
        }
    }
    async fn session_tool(&self, action: &str, p: &Value) -> ApiResult<Value> {
        match self.oc_control() {
            Some(m) => m.session_tool(action, p).await,
            None => Err(ApiError::unavailable_capability(
                "BLOCKED",
                "This session does not offer session tools.",
            )),
        }
    }
    async fn stop_task(&self, task_id: &str) -> ApiResult<()> {
        match self.oc_control() {
            Some(m) => m.stop_task(task_id).await,
            None => Err(ApiError::unavailable_capability(
                "BLOCKED",
                "Sub-agents of this session cannot be stopped from the phone.",
            )),
        }
    }
}

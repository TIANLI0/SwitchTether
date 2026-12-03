//! Google Antigravity (`agy`) sessions SwitchTether runs on its own `agy acp` process.
//!
//! `agy acp` is Antigravity's Agent Client Protocol server (ACP v1, JSON-RPC over stdio; see
//! docs/AGY_REMOTE.md for what was observed with agy 1.5.9). Conversations it opens are agy's
//! own: they are stored in agy's usual data directory and show up in `agy`'s history, CC Switch's
//! session list and SwitchTether's history like any other. This module holds the parts that do
//! not need a process: the mapping of ACP `session/update` notifications onto SwitchTether's
//! event kinds ([`AcpMapper`]), locating the binary, and the model catalog.

pub mod live;
pub mod managed;
pub mod transcript;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use serde_json::{json, Value};

use super::model::EventDraft;
use super::store::SessionLog;

/// Rolling status row of a session (shared with the DeepSeek Harness adapter and the
/// active-task count).
pub const STATUS_ID: &str = super::dsh::ROLLING_STATUS_ID;

/// agy's thinking levels (`thought_level` config option), in order.
pub const LEVELS: [&str; 4] = ["low", "medium", "high", "xhigh"];

/// Locate the real `agy` the way the desktop does (`agy_config::real_agy_bin`): PATH (the
/// login-shell PATH once the desktop has provided it), then the install locations. A wrapper
/// script an old CC Switch test build left in `~/.gemini/antigravity-cli/bin` is skipped.
pub fn find_agy_bin() -> Option<PathBuf> {
    let wrapper = |p: &PathBuf| {
        let s = p.to_string_lossy().replace('\\', "/");
        s.contains("/.gemini/antigravity-cli/bin/")
    };
    if let Some(p) = crate::util::which("agy").filter(|p| !wrapper(p)) {
        return Some(p);
    }
    let home = dirs::home_dir()?;
    let mut candidates =
        vec![home
            .join(".local")
            .join("bin")
            .join(if cfg!(windows) { "agy.exe" } else { "agy" })];
    if cfg!(windows) {
        if let Some(local) = dirs::data_local_dir() {
            candidates.push(local.join("agy").join("bin").join("agy.exe"));
        }
    } else {
        candidates.push(PathBuf::from("/opt/homebrew/bin/agy"));
        candidates.push(PathBuf::from("/usr/local/bin/agy"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// `agy models` output (`<alias>\t<display name>` per line) as pairs.
pub fn parse_models_output(out: &str) -> Vec<(String, String)> {
    out.lines()
        .filter_map(|l| l.trim().split_once('\t'))
        .map(|(id, name)| (id.trim().to_string(), name.trim().to_string()))
        .filter(|(id, name)| {
            !id.is_empty()
                && !name.is_empty()
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.:/".contains(c))
                && !name.chars().any(char::is_control)
        })
        .collect()
}

/// The signed-in CLI's model list (`agy models`, nothing written, no conversation), 20 s limit.
pub async fn list_models(bin: &std::path::Path) -> Option<Vec<(String, String)>> {
    let mut cmd = tokio::process::Command::new(bin);
    if let Some(path) = crate::util::child_path() {
        cmd.env("PATH", path);
    }
    cmd.arg("models")
        .current_dir(std::env::temp_dir())
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = tokio::time::timeout(std::time::Duration::from_secs(20), cmd.output())
        .await
        .ok()?
        .ok()?;
    let list = parse_models_output(&String::from_utf8_lossy(&out.stdout));
    (!list.is_empty()).then_some(list)
}

/// Splits agy's tiered model id (`gemini-4-neon-high`, "Gemini 4 Neon (High)") into the model
/// and its thinking level, when both the id and the display name say so.
fn split_tier(id: &str, name: &str) -> Option<(String, String, &'static str)> {
    LEVELS.iter().find_map(|lvl| {
        let base = id.strip_suffix(&format!("-{lvl}"))?;
        let (label, tier) = name.rsplit_once(" (")?;
        let tier = tier.strip_suffix(')')?;
        tier.eq_ignore_ascii_case(lvl)
            .then(|| (base.to_string(), label.trim().to_string(), *lvl))
    })
}

/// Model list in the shape `model_catalog` reads (`[{id, displayName, supportedEffortLevels}]`):
/// agy's tiered entries (`agy models`, ACP `availableModels`) grouped into one model with its
/// thinking levels, as agy's own picker shows them (model + "Thinking Level"). An entry without
/// a level stays as it is, with no levels.
pub fn group_models(pairs: &[(String, String)]) -> Value {
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, (String, Vec<&'static str>)> = HashMap::new();
    for (id, name) in pairs {
        let (base, label, lvl) = match split_tier(id, name) {
            Some((b, l, lvl)) => (b, l, Some(lvl)),
            None => (id.clone(), name.clone(), None),
        };
        let entry = groups.entry(base.clone()).or_insert_with(|| {
            order.push(base.clone());
            (label, Vec::new())
        });
        if let Some(l) = lvl {
            if !entry.1.contains(&l) {
                entry.1.push(l);
            }
        }
    }
    Value::Array(
        order
            .iter()
            .filter_map(|id| {
                let (label, mut levels) = groups.remove(id)?;
                levels.sort_by_key(|l| LEVELS.iter().position(|x| x == l));
                Some(json!({ "id": id, "displayName": label, "supportedEffortLevels": levels }))
            })
            .collect(),
    )
}

/// `(modelId, name)` pairs of an ACP `models.availableModels` list.
pub fn available_pairs(models: &Value) -> Vec<(String, String)> {
    models
        .get("availableModels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let id = m.get("modelId").and_then(Value::as_str)?;
            let name = m.get("name").and_then(Value::as_str).unwrap_or(id);
            Some((id.to_string(), name.to_string()))
        })
        .collect()
}

/// The values a `select` config option (`model`, `thought_level`, `mode`) offers.
pub fn option_values(config: &[Value], id: &str) -> Vec<String> {
    config
        .iter()
        .find(|o| o.get("id").and_then(Value::as_str) == Some(id))
        .and_then(|o| o.get("options").and_then(Value::as_array))
        .into_iter()
        .flatten()
        .filter_map(|o| o.get("value").and_then(Value::as_str).map(str::to_string))
        .collect()
}

/// Current value of a config option.
pub fn option_current(config: &[Value], id: &str) -> Option<String> {
    config
        .iter()
        .find(|o| o.get("id").and_then(Value::as_str) == Some(id))
        .and_then(|o| o.get("currentValue").and_then(Value::as_str))
        .map(str::to_string)
}

/// The `model` config value (and thinking level) a phone choice means. The phone may name a
/// grouped model (`gemini-4-neon` + effort `high`), one of agy's tiered ids
/// (`gemini-4-neon-high`) or its display name ("Gemini 4 Neon (High)"), as older desktops served
/// display names. `None`: agy does not offer that model.
pub fn resolve_model(
    config: &[Value],
    available: &[(String, String)],
    model: &str,
    effort: Option<&str>,
) -> Option<(String, Option<String>)> {
    let model = available
        .iter()
        .find(|(_, name)| name == model)
        .map(|(id, _)| id.as_str())
        .unwrap_or(model);
    let values = option_values(config, "model");
    if values.iter().any(|v| v == model) {
        return Some((model.to_string(), effort.map(str::to_string)));
    }
    if let Some(e) = effort {
        let tiered = format!("{model}-{e}");
        if values.contains(&tiered) {
            return Some((tiered, None));
        }
    }
    LEVELS.iter().find_map(|lvl| {
        let base = model.strip_suffix(&format!("-{lvl}"))?;
        values
            .iter()
            .any(|v| v == base)
            .then(|| (base.to_string(), Some(effort.unwrap_or(lvl).to_string())))
    })
}

/// SwitchTether permission mode id (`crate::agents::permission`) → agy's ACP session mode.
pub fn acp_mode(mode: &str) -> Option<&'static str> {
    match mode {
        "default" => Some("default"),
        "acceptEdits" => Some("accept-edits"),
        "auto" => Some("auto"),
        "plan" => Some("plan"),
        _ => None,
    }
}

/// agy's ACP session mode → SwitchTether permission mode id.
pub fn mode_from_acp(mode: &str) -> Option<&'static str> {
    match mode {
        "default" => Some("default"),
        "accept-edits" => Some("acceptEdits"),
        "auto" => Some("auto"),
        "plan" => Some("plan"),
        _ => None,
    }
}

fn clip(text: &str, max: usize) -> (String, bool) {
    let (p, truncated) = super::model::preview(text, max);
    (p, truncated)
}

/// Normalize Windows file-URI-style paths ACP emits (`/d:/develop/...` -> `d:/develop/...`).
pub(crate) fn normalize_acp_path(path: &str) -> String {
    if let Some(stripped) = path.strip_prefix('/') {
        let b = stripped.as_bytes();
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            return stripped.to_string();
        }
    }
    path.to_string()
}

fn normalize_acp_title(title: &str) -> String {
    if let Some(rest) = title.strip_prefix("File ") {
        let norm = normalize_acp_path(rest);
        if norm != rest {
            return format!("File {norm}");
        }
    }
    normalize_acp_path(title)
}

/// Tool category of an ACP tool call (`kind`, with agy's tool name as a hint).
fn category(kind: Option<&str>, name: Option<&str>) -> &'static str {
    match (kind, name) {
        (_, Some("write_file" | "write_to_file" | "create_file")) => "write",
        (_, Some("update_steps" | "task_boundary")) => "plan",
        (_, Some("ask_question")) => "question",
        (
            _,
            Some(
                "invoke_subagent" | "define_subagent" | "manage_task" | "manage_subagents"
                | "send_message" | "schedule" | "run_workflow" | "swarm",
            ),
        ) => "task",
        (_, Some(n))
            if n.starts_with("mcp_")
                || matches!(n, "call_mcp_tool" | "list_resources" | "read_resource") =>
        {
            "mcp"
        }
        (Some("execute"), _) => "shell",
        (Some("edit" | "delete" | "move"), _) => "edit",
        (Some("read"), _) => "read",
        (Some("search"), _) => "search",
        (Some("fetch"), _) => "web",
        (Some("think"), _) => "other",
        _ => "other",
    }
}

/// SwitchTether tool status of an ACP one.
fn tool_status(s: Option<&str>) -> &'static str {
    match s {
        Some("pending") => "pending",
        Some("in_progress") => "running",
        Some("completed") => "completed",
        Some("failed") => "failed",
        _ => "running",
    }
}

/// Text of ACP tool call `content` blocks and `rawOutput`.
fn tool_output(call: &Value) -> Option<String> {
    let from_content: Vec<String> = call
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|c| c.get("type").and_then(Value::as_str) == Some("content"))
        .filter_map(|c| c.pointer("/content/text").and_then(Value::as_str))
        .map(str::to_string)
        .collect();
    if !from_content.is_empty() {
        return Some(from_content.join("\n"));
    }
    call.pointer("/rawOutput/output")
        .and_then(Value::as_str)
        .map(str::to_string)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Open {
    User,
    Assistant,
    Reasoning,
}

/// Maps ACP `session/update` notifications of one session onto SwitchTether events.
///
/// Text chunks are joined into one streaming event per block (a user message, an answer, a
/// thought) until another kind of update starts; tool calls become `tool_call` rows (id
/// `tc:<toolCallId>`, updated in place) with a `tool_result` (`res:<toolCallId>`) once they
/// finish, file diffs `file_change` rows, `plan` updates one rolling `plan` row per turn. The end
/// of a prompt (its `stopReason`) closes the turn ([`AcpMapper::end_turn`]).
#[derive(Default)]
pub struct AcpMapper {
    /// Prefix of event ids: one per process run, so a resumed conversation never reuses ids of
    /// history already in the log.
    run: String,
    block: u64,
    turn: u64,
    open: Option<(Open, String, String)>,
    /// True after [`AcpMapper::start_turn_with_user`] recorded the phone's user message so an
    /// optional `user_message_chunk` echo from `agy acp` is not duplicated.
    skip_user_echo: bool,
    tools: HashMap<String, Value>,
    /// Subagent `conversationId` -> spawning `toolCallId`.
    subagent_calls: HashMap<String, String>,
    /// Background shell task id (full or short) -> spawning `toolCallId`.
    bg_tasks: HashMap<String, String>,
    task_steps: HashSet<u64>,
    last_task_scan: Option<std::time::Instant>,
    model: Option<String>,
}

impl AcpMapper {
    pub fn new(run: impl Into<String>) -> Self {
        Self {
            run: run.into(),
            ..Default::default()
        }
    }

    /// Model shown on answers (`model` config value).
    pub fn set_model(&mut self, model: Option<String>) {
        self.model = model;
    }

    fn turn_id(&self) -> String {
        format!("agy-{}-t{}", self.run, self.turn)
    }

    fn close(&mut self, log: &mut SessionLog, publish: bool) {
        // A user block is final from its first chunk (its data carries the phone's clientId).
        if let Some((kind, id, text)) = self.open.take().filter(|(k, _, _)| *k != Open::User) {
            log.upsert(self.text_event(kind, &id, &text, false), publish);
        }
    }

    fn text_event(&self, kind: Open, id: &str, text: &str, streaming: bool) -> EventDraft {
        let (kind, data) = match kind {
            Open::User => ("user_message", json!({ "text": text, "source": "phone" })),
            Open::Assistant => (
                "assistant_message",
                json!({ "text": clip(text, 64 * 1024).0, "model": self.model }),
            ),
            Open::Reasoning => (
                "reasoning",
                json!({ "text": clip(text, 32 * 1024).0, "summary": false }),
            ),
        };
        let mut d = EventDraft::new(id, kind, crate::util::now_rfc3339(), data);
        d.streaming = streaming;
        d.turn_id = Some(self.turn_id());
        d
    }

    fn chunk(&mut self, kind: Open, text: &str, log: &mut SessionLog, publish: bool) {
        if !matches!(&self.open, Some((k, _, _)) if *k == kind) {
            self.close(log, publish);
            if kind == Open::User {
                self.turn += 1;
            }
            self.block += 1;
            let id = format!("agy-{}-b{}", self.run, self.block);
            self.open = Some((kind, id, String::new()));
        }
        let Some((_, id, buf)) = self.open.as_mut() else {
            return;
        };
        buf.push_str(text);
        let (id, buf) = (id.clone(), buf.clone());
        if kind == Open::User && log.get(&id).is_some() {
            // Later chunks of a user message only extend its text.
            log.update(&id, publish, |e| e.data["text"] = json!(buf));
            return;
        }
        // A user message is stored final so the phone's optimistic bubble is matched (clientId)
        // at once; answers and thoughts stream until the block closes.
        let streaming = kind != Open::User;
        log.upsert(self.text_event(kind, &id, &buf, streaming), publish);
    }

    /// One `session/update` (`params.update`).
    pub fn apply(&mut self, update: &Value, log: &mut SessionLog, publish: bool) {
        let text = || {
            update
                .pointer("/content/text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        match update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            "user_message_chunk" => {
                if self.skip_user_echo {
                    return;
                }
                let t = text();
                if update.pointer("/content/type").and_then(Value::as_str) == Some("text") {
                    self.chunk(Open::User, &t, log, publish);
                }
            }
            "agent_message_chunk" => {
                self.skip_user_echo = false;
                self.chunk(Open::Assistant, &text(), log, publish);
            }
            "agent_thought_chunk" => {
                self.skip_user_echo = false;
                self.chunk(Open::Reasoning, &text(), log, publish);
            }
            "tool_call" | "tool_call_update" => {
                self.skip_user_echo = false;
                self.close(log, publish);
                self.tool(update, log, publish);
            }
            "plan" => {
                self.skip_user_echo = false;
                self.close(log, publish);
                let items: Vec<Value> = update
                    .get("entries")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|e| {
                        json!({
                            "text": e.get("content").and_then(Value::as_str).unwrap_or_default(),
                            "status": match e.get("status").and_then(Value::as_str) {
                                Some("in_progress") => "in_progress",
                                Some("completed") => "completed",
                                _ => "pending",
                            },
                        })
                    })
                    .collect();
                let mut d = EventDraft::new(
                    format!("agy-{}-plan{}", self.run, self.turn),
                    "plan",
                    crate::util::now_rfc3339(),
                    json!({ "items": items }),
                );
                d.turn_id = Some(self.turn_id());
                log.upsert(d, publish);
            }
            // Session state (models, modes, commands, context) is kept by the session itself.
            _ => {}
        }
    }

    // Recent agy builds omit some tool results from ACP, notably manage_task.
    // Read their generated transcript from this conversation and keep the ACP IDs
    // so the timeline updates the existing cards.
    pub(super) fn recover_task_updates(
        &mut self,
        session_id: &str,
        log: &mut SessionLog,
        settled: bool,
    ) {
        if !settled
            && self
                .last_task_scan
                .is_some_and(|last| last.elapsed() < std::time::Duration::from_millis(500))
        {
            return;
        }
        let mut calls: Vec<_> = self
            .tools
            .iter()
            .filter_map(|(id, call)| {
                let name = call["name"].as_str()?;
                let args = call.get("rawInput").or_else(|| call.get("args"))?;
                let needs_result = transcript::is_background_control_tool(name)
                    && tool_output(call).is_none()
                    && matches!(call["status"].as_str(), Some("completed" | "failed"));
                let needs_task_id = name == "run_command"
                    && log
                        .get(&format!("tc:{id}"))
                        .is_some_and(|e| e.data.get("taskId").is_none())
                    && args["WaitMsBeforeAsync"].as_u64().is_some_and(|ms| ms > 0);
                if !needs_result && !needs_task_id {
                    return None;
                }
                let event = log.get(&format!("tc:{id}"))?;
                Some((
                    event.seq,
                    id.clone(),
                    name.to_string(),
                    args.clone(),
                    event.ts.clone(),
                ))
            })
            .collect();
        if calls.is_empty() {
            return;
        }
        self.last_task_scan = Some(std::time::Instant::now());
        calls.sort_by_key(|c| c.0);
        for (step, name, args, ts, result) in transcript::recent_task_results(session_id) {
            if self.task_steps.contains(&step) {
                continue;
            }
            let Some(timestamp) = chrono::DateTime::parse_from_rfc3339(&ts)
                .ok()
                .map(|ts| ts.timestamp_millis())
            else {
                continue;
            };
            let Some(index) = calls.iter().position(|(_, _, n, a, created)| {
                n == &name
                    && a == &args
                    && chrono::DateTime::parse_from_rfc3339(created)
                        .ok()
                        .map(|ts| ts.timestamp_millis())
                        .is_some_and(|ms| timestamp >= ms - 2_000)
            }) else {
                continue;
            };
            let id = &calls[index].1;
            if name == "run_command" {
                let Some((full, short)) = transcript::parse_background_task_id(&result) else {
                    continue;
                };
                self.bg_tasks.insert(full, id.clone());
                self.bg_tasks.insert(short.clone(), id.clone());
                let path = transcript::parse_task_log_file(&result);
                log.update(&format!("tc:{id}"), true, |e| {
                    e.data["background"] = json!(true);
                    e.data["taskId"] = json!(short);
                    if matches!(e.data["status"].as_str(), Some("running" | "pending")) {
                        e.data["status"] = json!("running");
                    }
                    if let Some(path) = path {
                        e.data["outputFile"] = json!(path);
                    }
                });
                if let Some(call) = self.tools.get_mut(id) {
                    call["background"] = json!(true);
                }
            } else {
                let cleaned = transcript::strip_timestamps_header(&result);
                let failed = cleaned.starts_with("Encountered error in tool execution:");
                self.tool(
                    &json!({
                        "toolCallId": id,
                        "status": if failed { "failed" } else { "completed" },
                        "rawOutput": { "output": cleaned },
                    }),
                    log,
                    true,
                );
            }
            self.task_steps.insert(step);
            calls.remove(index);
        }
    }

    fn tool(&mut self, update: &Value, log: &mut SessionLog, publish: bool) {
        let Some(call_id) = update
            .get("toolCallId")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            return;
        };
        // `tool_call_update` repeats only what changed: merge onto what is known.
        let merged = {
            let entry = self
                .tools
                .entry(call_id.clone())
                .or_insert_with(|| json!({}));
            if let (Some(o), Some(u)) = (entry.as_object_mut(), update.as_object()) {
                for (k, v) in u {
                    if !v.is_null() {
                        o.insert(k.clone(), v.clone());
                    }
                }
            }
            entry.clone()
        };
        let name = merged.get("name").and_then(Value::as_str);
        let kind = merged.get("kind").and_then(Value::as_str);
        let out_text = tool_output(&merged);
        let status = if name == Some("run_command")
            && out_text
                .as_deref()
                .is_some_and(transcript::is_cancelled_command)
        {
            "interrupted"
        } else {
            tool_status(merged.get("status").and_then(Value::as_str))
        };
        let input = merged
            .get("rawInput")
            .or_else(|| merged.get("args"))
            .cloned()
            .unwrap_or(Value::Null);
        let files: Vec<Value> = merged
            .get("locations")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|l| l.get("path").and_then(Value::as_str))
            .map(|p| json!({ "path": normalize_acp_path(p) }))
            .collect();
        let raw_title = merged
            .get("title")
            .and_then(Value::as_str)
            .or(name)
            .unwrap_or("Tool");
        let title = if name == Some("manage_task")
            && matches!(
                raw_title.trim().to_ascii_lowercase().as_str(),
                "" | "manage_task"
                    | "run manage_task"
                    | "tool"
                    | "list"
                    | "status"
                    | "kill"
                    | "send_input"
            ) {
            transcript::manage_task_title(&input)
        } else {
            normalize_acp_title(raw_title)
        };
        let mut data = json!({
            "callId": call_id,
            "name": name.unwrap_or("tool"),
            "title": crate::redact::redact_text(&title),
            "category": category(kind, name),
            "input": input,
            "status": status,
        });
        let mut input = input;
        crate::redact::redact_json(&mut input);
        if kind == Some("execute") || matches!(name, Some("run_command" | "run_shell_command")) {
            if let Some(cmd) = input
                .get("CommandLine")
                .or_else(|| input.get("command"))
                .and_then(Value::as_str)
                .map(str::to_string)
            {
                data["input"] = input.clone();
                data["input"]["command"] = json!(cmd);
            } else {
                data["input"] = input.clone();
            }
        } else if name == Some("invoke_subagent") {
            if let Some(p) = input.get("Prompt").cloned() {
                input["prompt"] = p;
            }
            data["input"] = input.clone();
        } else {
            data["input"] = input.clone();
        }
        if !files.is_empty() {
            data["files"] = json!(files);
        }
        if let Some(code) = merged
            .pointer("/rawOutput/exit_code")
            .and_then(Value::as_i64)
        {
            data["exitCode"] = json!(code);
        }

        let tc_event_id = format!("tc:{call_id}");
        let existing = log.get(&tc_event_id);
        if let Some(prev) = existing {
            for key in ["background", "taskId", "outputFile", "finishedAt"] {
                if let Some(value) = prev.data.get(key) {
                    data[key] = value.clone();
                }
            }
        }
        let tool_started_at = existing.map_or_else(crate::util::now_rfc3339, |e| e.ts.clone());
        let tool_turn = existing
            .and_then(|e| e.turn_id.clone())
            .unwrap_or_else(|| self.turn_id());
        if let Some(raw_out) = &out_text {
            if let Some((full_id, short_id)) = transcript::parse_background_task_id(raw_out) {
                data["background"] = json!(true);
                data["taskId"] = json!(short_id);
                data["status"] = json!("running");
                self.bg_tasks.insert(full_id, call_id.clone());
                self.bg_tasks.insert(short_id, call_id.clone());
                if let Some(o) = self.tools.get_mut(&call_id).and_then(Value::as_object_mut) {
                    o.insert("background".into(), json!(true));
                }
            }
            if let Some(out_file) = transcript::parse_step_output_file(raw_out)
                .or_else(|| transcript::parse_task_log_file(raw_out))
            {
                data["outputFile"] = json!(out_file);
            }
        }

        let mut d = EventDraft::new(tc_event_id.clone(), "tool_call", tool_started_at, data);
        d.turn_id = Some(tool_turn.clone());
        log.upsert(d, publish);

        if matches!(name, Some("update_steps" | "task_boundary")) {
            if let Some(mut plan) =
                transcript::plan_draft_from_steps(&input, &crate::util::now_rfc3339())
            {
                plan.id = format!("agy-{}-plan{}", self.run, self.turn);
                plan.turn_id = Some(self.turn_id());
                log.upsert(plan, publish);
            }
        }
        if name == Some("ask_question") && matches!(status, "pending" | "completed" | "failed") {
            let resolved = matches!(status, "completed" | "failed");
            let answer_text = resolved.then_some(out_text.as_deref()).flatten();
            if let Some(mut q) = transcript::build_question_event(
                &call_id,
                &input,
                resolved,
                answer_text,
                &crate::util::now_rfc3339(),
            ) {
                q.turn_id = Some(self.turn_id());
                if !log
                    .get(&q.id)
                    .is_some_and(|existing| existing.data["resolved"] == true)
                {
                    log.upsert(q, publish);
                }
            }
        }

        if !matches!(status, "completed" | "failed" | "interrupted") {
            return;
        }
        let mut emitted_diff = false;
        for (i, diff) in merged
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|c| c.get("type").and_then(Value::as_str) == Some("diff"))
            .enumerate()
        {
            emitted_diff = true;
            let raw_path = diff.get("path").and_then(Value::as_str).unwrap_or("");
            let path = normalize_acp_path(raw_path);
            let new = diff.get("newText").and_then(Value::as_str).unwrap_or("");
            let old = diff.get("oldText").and_then(Value::as_str);
            let (raw_diff, additions, deletions) = super::model::unified_diff(&path, old, new);
            if old.is_some() && raw_diff.is_empty() {
                continue;
            }
            let redacted = crate::redact::redact_text(&raw_diff);
            let (p, truncated) = clip(&redacted, 256 * 1024);
            let mut f = EventDraft::new(
                format!("fc:{call_id}:{i}"),
                "file_change",
                crate::util::now_rfc3339(),
                json!({
                    "callId": call_id,
                    "path": crate::redact::redact_text(&path),
                    "change": if old.is_none() { "add" } else { "modify" },
                    "diff": p,
                    "additions": additions,
                    "deletions": deletions,
                    "truncated": truncated,
                }),
            );
            if truncated {
                f.payload = Some(redacted);
            }
            f.parent_id = Some(tc_event_id.clone());
            f.turn_id = Some(self.turn_id());
            log.upsert(f, publish);
        }
        if !emitted_diff && status == "completed" {
            let path = input
                .get("Path")
                .or_else(|| input.get("TargetFile"))
                .or_else(|| input.get("path"))
                .and_then(Value::as_str);
            if let (Some(n), Some(p)) = (name, path) {
                let ts_now = crate::util::now_rfc3339();
                let fallback = match n {
                    "edit_file" | "replace_file_content" | "multi_replace_file_content" => {
                        transcript::edit_file_change_draft(&call_id, n, p, &input, &ts_now)
                    }
                    "write_file" | "write_to_file" => {
                        transcript::write_file_change_draft(&call_id, p, &input, &ts_now)
                    }
                    _ => None,
                };
                if let Some(mut fc) = fallback {
                    fc.parent_id = Some(tc_event_id.clone());
                    fc.turn_id = Some(self.turn_id());
                    log.upsert(fc, publish);
                }
            }
        }
        if let Some(out) = out_text {
            if name == Some("invoke_subagent") {
                if let Some(agent_id) = transcript::parse_created_subagent_id(&out) {
                    let role = input
                        .get("Role")
                        .or_else(|| input.get("TypeName"))
                        .and_then(Value::as_str)
                        .unwrap_or("Subagent");
                    let agent_type = input
                        .get("TypeName")
                        .and_then(Value::as_str)
                        .unwrap_or("subagent");
                    let model = input
                        .get("Model")
                        .and_then(Value::as_str)
                        .filter(|m| !m.is_empty() && *m != "inherit");
                    self.subagent_calls
                        .insert(agent_id.clone(), call_id.clone());
                    let mut sa = EventDraft::new(
                        format!("sa:{call_id}"),
                        "subagent",
                        crate::util::now_rfc3339(),
                        json!({
                            "agentId": agent_id,
                            "description": crate::redact::redact_text(role),
                            "agentType": agent_type,
                            "model": model,
                            "background": true,
                            "status": if status == "failed" { "failed" } else { "running" },
                            "callId": call_id,
                        }),
                    );
                    sa.parent_id = Some(tc_event_id.clone());
                    sa.turn_id = Some(self.turn_id());
                    log.upsert(sa, publish);
                }
            } else if name == Some("manage_subagents") && status == "completed" {
                let action = input.get("Action").and_then(Value::as_str).unwrap_or("");
                let targets: Vec<String> = if action == "kill_all" {
                    self.subagent_calls.values().cloned().collect()
                } else if action == "kill" {
                    input
                        .get("ConversationIds")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .filter_map(|aid| self.subagent_calls.get(aid).cloned())
                        .collect()
                } else {
                    Vec::new()
                };
                let now = crate::util::now_rfc3339();
                for target_call in targets {
                    log.update(&format!("sa:{target_call}"), publish, |e| {
                        if e.data.get("status").and_then(Value::as_str) == Some("running") {
                            e.data["status"] = json!("interrupted");
                            e.data["finishedAt"] = json!(now);
                        }
                    });
                }
            } else if name == Some("manage_task") && status == "completed" {
                let action = transcript::task_arg(&input, "Action")
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if let Some(tid) = transcript::task_arg(&input, "TaskId") {
                    let short_tid = transcript::short_task_id(&tid);
                    let target = self
                        .bg_tasks
                        .get(&tid)
                        .or_else(|| self.bg_tasks.get(short_tid))
                        .map(|id| format!("tc:{id}"))
                        .or_else(|| {
                            log.iter()
                                .find(|event| {
                                    event.kind == "tool_call" && event.data["taskId"] == short_tid
                                })
                                .map(|event| event.id.clone())
                        });
                    if let Some(target_event) = target {
                        let new_status = if action == "kill" {
                            Some("interrupted")
                        } else if action == "status" {
                            transcript::parse_manage_task_status(&out)
                        } else {
                            None
                        };
                        let task_log = transcript::parse_task_log_file(&out);
                        if new_status.is_some() || task_log.is_some() {
                            let now = crate::util::now_rfc3339();
                            let code = transcript::parse_exit_code(&out);
                            log.update(&target_event, publish, |e| {
                                if let Some(path) = &task_log {
                                    if e.data.get("outputFile").is_none() {
                                        e.data["outputFile"] = json!(path);
                                    }
                                }
                                if let Some(st) = new_status {
                                    if e.data.get("status").and_then(Value::as_str)
                                        == Some("running")
                                    {
                                        e.data["status"] = json!(st);
                                        e.data["finishedAt"] = json!(now);
                                        if let Some(c) = code {
                                            e.data["exitCode"] = json!(c);
                                        }
                                    }
                                }
                            });
                        }
                    }
                }
            } else if name == Some("send_message") && status == "completed" {
                if let Some(recipient) = input.get("Recipient").and_then(Value::as_str) {
                    if let Some(target_call) = self.subagent_calls.get(recipient).cloned() {
                        log.update(&format!("sa:{target_call}"), publish, |e| {
                            if e.data.get("status").and_then(Value::as_str) != Some("running") {
                                e.data["status"] = json!("running");
                                if let Some(obj) = e.data.as_object_mut() {
                                    obj.remove("finishedAt");
                                }
                            }
                        });
                    }
                }
            }
            let out = crate::redact::redact_text(&out);
            let (p, truncated) = clip(&out, 8 * 1024);
            let mut data = json!({
                "callId": call_id, "isError": matches!(status, "failed" | "interrupted"), "text": p,
                "truncated": truncated, "bytes": out.len(),
            });
            if let Some(code) = merged
                .pointer("/rawOutput/exit_code")
                .and_then(Value::as_i64)
            {
                data["exitCode"] = json!(code);
            }
            let mut r = EventDraft::new(
                format!("res:{call_id}"),
                "tool_result",
                crate::util::now_rfc3339(),
                data,
            );
            if truncated {
                r.payload = Some(out);
            }
            r.parent_id = Some(format!("tc:{call_id}"));
            r.turn_id = Some(tool_turn);
            log.upsert(r, publish);
        }
    }

    /// The prompt settled with `stopReason` (`end_turn`, `cancelled`, `max_tokens`, `refusal`,
    /// …) and its `usage`: open blocks are closed, unfinished tool calls marked interrupted, the
    /// turn's token usage and the rolling status recorded.
    pub fn end_turn(
        &mut self,
        stop_reason: &str,
        usage: Option<&Value>,
        log: &mut SessionLog,
        publish: bool,
    ) {
        self.close(log, publish);
        self.skip_user_echo = false;
        let cancelled = stop_reason == "cancelled";
        let unfinished: Vec<String> = self
            .tools
            .iter()
            .filter(|(_, t)| {
                t.get("background").and_then(Value::as_bool) != Some(true)
                    && !(stop_reason == "end_turn"
                        && t["name"] == "ask_question"
                        && t["status"] == "pending")
                    && !matches!(
                        t.get("status").and_then(Value::as_str),
                        Some("completed" | "failed")
                    )
            })
            .map(|(k, _)| k.clone())
            .collect();
        for id in unfinished {
            self.tools.remove(&id);
            log.update(&format!("tc:{id}"), publish, |e| {
                e.data["status"] = json!(if cancelled { "interrupted" } else { "failed" });
            });
        }
        self.tools.retain(|_, call| {
            (call["background"] == true
                && !matches!(call["status"].as_str(), Some("completed" | "failed")))
                || (stop_reason == "end_turn"
                    && call["name"] == "ask_question"
                    && call["status"] == "pending")
        });
        if let Some(u) = usage.filter(|u| u.is_object()) {
            let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
            let mut d = EventDraft::new(
                format!("agy-{}-usage{}", self.run, self.turn),
                "usage",
                crate::util::now_rfc3339(),
                json!({
                    "inputTokens": n("inputTokens"),
                    "outputTokens": n("outputTokens") + n("thoughtTokens"),
                    "cacheReadTokens": n("cachedReadTokens"),
                    "cacheWriteTokens": n("cachedWriteTokens"),
                }),
            );
            d.turn_id = Some(self.turn_id());
            log.upsert(d, publish);
        }
        let (state, detail) = match stop_reason {
            "end_turn" => ("idle", None),
            "cancelled" => ("interrupted", None),
            other => ("idle", Some(other.to_string())),
        };
        let mut data = json!({ "state": state });
        if let Some(d) = detail {
            data["detail"] = json!(d);
        }
        log.upsert(
            EventDraft::new(STATUS_ID, "status", crate::util::now_rfc3339(), data),
            publish,
        );
    }

    /// A turn starts (the phone's prompt was sent).
    pub fn start_turn(&mut self, log: &mut SessionLog, publish: bool) {
        log.upsert(
            EventDraft::new(
                STATUS_ID,
                "status",
                crate::util::now_rfc3339(),
                json!({ "state": "running" }),
            ),
            publish,
        );
    }

    /// Record the user's outgoing message immediately when `session/prompt` is sent, so versions
    /// of `agy acp` that do not echo `user_message_chunk` (or drop image blocks from the echo)
    /// still show the user's message and reconcile the phone's optimistic bubble.
    pub fn start_turn_with_user(
        &mut self,
        text: &str,
        images: &[super::managed::ImageAttachment],
        log: &mut SessionLog,
        publish: bool,
    ) {
        self.close(log, publish);
        self.turn += 1;
        self.block += 1;
        let id = format!("agy-{}-b{}", self.run, self.block);
        let image_items: Vec<Value> = images
            .iter()
            .take(4)
            .map(|img| {
                json!({
                    "mediaType": img.media_type,
                    "data": img.data_base64,
                })
            })
            .collect();
        let mut data = json!({
            "text": text,
            "source": "phone",
        });
        if !image_items.is_empty() {
            data["images"] = json!(image_items.len());
            data["imageItems"] = json!(image_items);
        }
        let mut d = EventDraft::new(id, "user_message", crate::util::now_rfc3339(), data);
        d.turn_id = Some(self.turn_id());
        log.upsert(d, publish);
        self.skip_user_echo = true;
        self.start_turn(log, publish);
    }
}

/// Antigravity's built-in slash commands, served before the first prompt's
/// `available_commands_update` arrives from `agy acp`.
pub fn default_commands() -> Vec<Value> {
    const BUILTINS: &[(&str, &str, &str)] = &[
        (
            "goal",
            "Run until the specified goal is completely finished.",
            "[goal]",
        ),
        (
            "compact",
            "Compact the conversation now (summarize history to free up the context window).",
            "",
        ),
        (
            "schedule",
            "Run an instruction on a recurring schedule or as a one-time timer.",
            "[schedule and prompt]",
        ),
        ("browser", "Invoke a browser agent for web tasks.", "[task]"),
        (
            "plan",
            "Plan carefully before executing a task.",
            "[instructions]",
        ),
        ("grill-me", "Interview me to align on a plan.", "[topic]"),
        (
            "teamwork",
            "Invoke a team of agents to autonomously tackle large projects.",
            "[project]",
        ),
        (
            "learn",
            "Reflect on recent successes or corrections to capture reusable skills or rules.",
            "",
        ),
        (
            "boost",
            "Invoke the Boost multi-agent orchestrator for complex tasks.",
            "[task]",
        ),
        (
            "swarm",
            "Run a swarm of agents working in parallel on one task.",
            "[task]",
        ),
    ];
    BUILTINS
        .iter()
        .map(|(n, d, a)| json!({ "name": n, "description": d, "argumentHint": a }))
        .collect()
}

/// Formats the latest `plan` event (`items`) or `<brain_dir>/implementation_plan.md` artifact as
/// a `PlanView` (`{ exists, content, path }`).
pub fn plan_view(brain_dir: Option<&std::path::Path>, lg: &SessionLog) -> Value {
    if let Some((md, path)) = brain_dir.and_then(live::read_brain_plan) {
        return json!({
            "exists": true,
            "content": md,
            "path": path,
        });
    }
    let items = lg
        .iter()
        .filter(|e| e.kind == "plan")
        .filter_map(|e| e.data.get("items").and_then(Value::as_array))
        .last();
    if let Some(items) = items.filter(|a| !a.is_empty()) {
        let mut md = String::new();
        for item in items {
            let text = item.get("text").and_then(Value::as_str).unwrap_or("");
            if text.is_empty() {
                continue;
            }
            let marker = match item.get("status").and_then(Value::as_str) {
                Some("completed" | "done") => "[x]",
                Some("in_progress") => "[-]",
                _ => "[ ]",
            };
            md.push_str(&format!(
                "- {marker} {}\n",
                crate::redact::redact_text(text)
            ));
        }
        if !md.trim().is_empty() {
            return json!({ "exists": true, "content": md.trim_end() });
        }
    }
    json!({ "exists": false, "content": Value::Null })
}

/// Reads the output of a background task in an Antigravity session (`outputFile` on a whitelisted
/// `.system_generated/steps/<N>/output.txt`, else the tool result stored in `lg`).
pub fn task_output(
    lg: &SessionLog,
    task_id: &str,
    session_id: &str,
) -> crate::error::ApiResult<Value> {
    let call = lg.iter().find(|e| {
        e.kind == "tool_call"
            && (e.data.get("taskId").and_then(Value::as_str)
                == Some(transcript::short_task_id(task_id))
                || e.data.get("callId").and_then(Value::as_str) == Some(task_id))
    });
    if let Some(path) = call
        .and_then(|e| e.data.get("outputFile").and_then(Value::as_str))
        .map(std::path::PathBuf::from)
        .and_then(|p| transcript::task_output_in_conversation(&p, session_id))
    {
        return super::read_task_output(&path);
    }
    if let Some(call) = call {
        let cid = call
            .data
            .get("callId")
            .and_then(Value::as_str)
            .unwrap_or(&call.id);
        let res_id = format!("res:{cid}");
        if let Some(text) = lg.payload(&res_id).map(String::from).or_else(|| {
            lg.get(&res_id)
                .and_then(|r| r.data.get("text").and_then(Value::as_str).map(String::from))
        }) {
            let redacted = crate::redact::redact_text(&text);
            let cut = redacted.len().saturating_sub(64 * 1024);
            let cut = (cut..=redacted.len())
                .find(|i| redacted.is_char_boundary(*i))
                .unwrap_or(redacted.len());
            return Ok(json!({
                "output": &redacted[cut..],
                "totalBytes": redacted.len(),
                "truncated": cut > 0,
            }));
        }
    }
    Err(crate::error::ApiError::not_found(
        "no output file for this task",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Recorded `agy acp` traffic (agy 1.5.9), `{dir: in|out, msg}` per line.
    pub(crate) fn fixture(name: &str) -> Vec<Value> {
        let text = match name {
            "new" => include_str!("../../../tests/fixtures/agy/acp_new_session.jsonl"),
            "turns" => include_str!("../../../tests/fixtures/agy/acp_turns.jsonl"),
            "permission" => include_str!("../../../tests/fixtures/agy/acp_permission.jsonl"),
            _ => include_str!("../../../tests/fixtures/agy/acp_load_replay.jsonl"),
        };
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// Feeds a recording through the mapper like the session does.
    fn replay(lines: &[Value]) -> SessionLog {
        let mut log = SessionLog::new("agy:x", None);
        let mut m = AcpMapper::new("r1");
        for l in lines.iter().filter(|l| l["dir"] == "in") {
            let msg = &l["msg"];
            if msg["method"] == "session/update" {
                m.apply(&msg["params"]["update"], &mut log, false);
            } else if let Some(r) = msg["result"]["stopReason"].as_str() {
                m.end_turn(r, msg["result"].get("usage"), &mut log, false);
            }
        }
        log
    }

    #[test]
    fn recorded_turns_map_to_messages_tools_and_a_cancelled_turn() {
        let log = replay(&fixture("turns"));
        let kinds: Vec<&str> = log.iter().map(|e| e.kind.as_str()).collect();
        let users: Vec<&str> = log
            .iter()
            .filter(|e| e.kind == "user_message")
            .map(|e| e.data["text"].as_str().unwrap())
            .collect();
        assert_eq!(users.len(), 2, "{kinds:?}");
        assert!(users[0].starts_with("Run the shell command"));
        let call = log
            .iter()
            .find(|e| e.kind == "tool_call")
            .expect("tool call");
        assert_eq!(call.data["category"], "shell");
        assert_eq!(call.data["status"], "completed");
        assert_eq!(call.data["input"]["command"], "echo hi");
        assert_eq!(call.data["exitCode"], 0);
        let res = log.iter().find(|e| e.kind == "tool_result").unwrap();
        assert_eq!(res.parent_id.as_deref(), Some(call.id.as_str()));
        assert!(res.data["text"].as_str().unwrap().contains("hi"));
        let answers: Vec<&str> = log
            .iter()
            .filter(|e| e.kind == "assistant_message")
            .map(|e| e.data["text"].as_str().unwrap())
            .collect();
        assert_eq!(answers[0], "The output was `hi`.");
        // The cancelled answer is one block, closed (not streaming), joined from its chunks.
        let last = log
            .iter()
            .filter(|e| e.kind == "assistant_message")
            .last()
            .unwrap();
        assert!(!last.streaming);
        assert!(last.data["text"]
            .as_str()
            .unwrap()
            .starts_with("1. Apple: Crisp and sweet"));
        assert_eq!(log.get(STATUS_ID).unwrap().data["state"], "interrupted");
        let usage: Vec<_> = log.iter().filter(|e| e.kind == "usage").collect();
        assert_eq!(usage.len(), 2);
        assert_eq!(usage[0].data["cacheReadTokens"], 28806);
    }

    #[test]
    fn recorded_file_write_becomes_a_change_and_permission_turn_completes() {
        let log = replay(&fixture("permission"));
        let call = log.iter().find(|e| e.kind == "tool_call").unwrap();
        assert_eq!(call.data["input"]["command"], "Remove-Item hello.txt");
        assert_eq!(call.data["status"], "completed");
        assert_eq!(log.get(STATUS_ID).unwrap().data["state"], "idle");
        // The write of the earlier recording: a `file_change` under its call.
        let mut log = SessionLog::new("agy:x", None);
        let mut m = AcpMapper::new("r1");
        m.apply(
            &json!({"sessionUpdate":"tool_call_update","toolCallId":"w1","name":"write_file","status":"completed","kind":"edit","title":"File hello.txt","locations":[{"path":"/C:/w/hello.txt"}],"rawInput":{"Content":"hi","Path":"C:\\w\\hello.txt"},"rawOutput":{},"content":[{"type":"diff","path":"/C:/w/hello.txt","newText":"hi"}]}),
            &mut log,
            false,
        );
        let fc = log.iter().find(|e| e.kind == "file_change").unwrap();
        assert_eq!(fc.data["change"], "add");
        assert_eq!(fc.data["additions"], 1);
        assert_eq!(fc.data["path"], "C:/w/hello.txt");
        let diff_str = fc.data["diff"].as_str().unwrap();
        assert!(diff_str.contains("--- /dev/null"));
        assert!(diff_str.contains("+++ b/C:/w/hello.txt"));
        assert!(diff_str.contains("@@ -0,0 +1,1 @@"));
        assert_eq!(fc.parent_id.as_deref(), Some("tc:w1"));
        let tc = log.get("tc:w1").unwrap();
        assert_eq!(tc.data["category"], "write");
        assert_eq!(tc.data["files"][0]["path"], "C:/w/hello.txt");
    }

    #[test]
    fn acp_whole_file_diff_produces_compact_unified_diff_and_normalizes_windows_paths() {
        let mut old_lines: Vec<String> = (1..=651).map(|i| format!("line {i}")).collect();
        let old = old_lines.join("\n");
        old_lines[54] = "line 55 edited".into();
        old_lines.insert(55, "inserted A".into());
        old_lines.insert(56, "inserted B".into());
        let new = old_lines.join("\n");

        let mut log = SessionLog::new("agy:x", None);
        let mut m = AcpMapper::new("r1");
        m.apply(
            &json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "e1",
                "name": "edit_file",
                "status": "completed",
                "kind": "edit",
                "title": "File /d:/develop/SwitchTether/live.rs",
                "locations": [{"path": "/d:/develop/SwitchTether/live.rs"}],
                "content": [{
                    "type": "diff",
                    "path": "/d:/develop/SwitchTether/live.rs",
                    "oldText": old,
                    "newText": new,
                }]
            }),
            &mut log,
            false,
        );
        let tc = log.get("tc:e1").unwrap();
        assert_eq!(tc.data["title"], "File d:/develop/SwitchTether/live.rs");
        assert_eq!(
            tc.data["files"][0]["path"],
            "d:/develop/SwitchTether/live.rs"
        );
        let fc = log.get("fc:e1:0").unwrap();
        assert_eq!(fc.data["change"], "modify");
        assert_eq!(fc.data["path"], "d:/develop/SwitchTether/live.rs");
        assert_eq!(fc.data["additions"], 3);
        assert_eq!(fc.data["deletions"], 1);
        assert_eq!(fc.data["truncated"], false);
        let diff = fc.data["diff"].as_str().unwrap();
        assert!(diff.starts_with(
            "--- a/d:/develop/SwitchTether/live.rs\n+++ b/d:/develop/SwitchTether/live.rs\n"
        ));
        assert!(diff.contains("@@ -52,7 +52,9 @@\n"));
        assert!(diff.contains("-line 55\n"));
        assert!(diff.contains("+line 55 edited\n+inserted A\n+inserted B\n"));
        assert!(
            diff.len() < 1024,
            "diff should only contain the hunk, not the whole file"
        );
    }

    #[test]
    fn start_turn_with_user_records_prompt_once_and_skips_duplicate_echo() {
        let mut log = SessionLog::new("agy:x", None);
        log.expect_user_message("hello", "cmd-1");
        let mut m = AcpMapper::new("r1");
        m.start_turn_with_user("hello", &[], &mut log, false);
        // Optional echo from older agy acp versions is skipped.
        m.apply(
            &json!({"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "hello"}}),
            &mut log,
            false,
        );
        m.apply(
            &json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hi"}}),
            &mut log,
            false,
        );
        m.end_turn("end_turn", None, &mut log, false);

        let users: Vec<_> = log.iter().filter(|e| e.kind == "user_message").collect();
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].data["text"], "hello");
        assert_eq!(users[0].data["clientId"], "cmd-1");
    }

    #[test]
    fn manage_task_acp_updates_the_original_background_call() {
        let mut log = SessionLog::new("agy:tasks", None);
        let mut mapper = AcpMapper::new("r1");
        mapper.apply(
            &json!({"sessionUpdate":"tool_call", "toolCallId":"build", "name":"run_command", "status":"completed", "rawInput":{"CommandLine":"cargo test"}, "content":[{"type":"content", "content":{"type":"text", "text":"Tool is running as a background task with task id: conv/task-1"}}]}),
            &mut log, false,
        );
        assert_eq!(log.get("tc:build").unwrap().data["status"], "running");
        for (id, task_status, expected) in [
            ("check1", "RUNNING", "running"),
            ("check2", "DONE", "completed"),
        ] {
            mapper.apply(
                &json!({"sessionUpdate":"tool_call", "toolCallId":id, "name":"manage_task", "title":"status", "status":"completed", "rawInput":{"Action":"status", "TaskId":"conv/task-1"}, "content":[{"type":"content", "content":{"type":"text", "text":format!("Task: conv/task-1\nStatus: {task_status}\nLog output:\n1 completed")}}]}),
                &mut log, false,
            );
            assert_eq!(log.get("tc:build").unwrap().data["status"], expected);
            assert_eq!(
                log.get(&format!("tc:{id}")).unwrap().data["title"],
                "Task status: task-1"
            );
        }
    }

    #[test]
    fn models_group_into_thinking_levels_and_resolve_back() {
        let pairs = parse_models_output(
            "gemini-4-neon-high\tGemini 4 Neon (High)\ngemini-4-neon-low\tGemini 4 Neon (Low)\n\
             gemini-pro-orchestrator\tOrchestrator (Carbon)\ngpt-oss-120b-medium\tGPT-OSS 120B (Medium)\n\
             garbage line\nbad id!\tX\n",
        );
        assert_eq!(pairs.len(), 4);
        let g = group_models(&pairs);
        assert_eq!(
            g[0],
            json!({"id": "gemini-4-neon", "displayName": "Gemini 4 Neon", "supportedEffortLevels": ["low", "high"]})
        );
        assert_eq!(g[1]["id"], "gemini-pro-orchestrator");
        assert_eq!(g[1]["supportedEffortLevels"], json!([]));
        assert_eq!(g[2]["id"], "gpt-oss-120b");
        // The recorded session's own config options and models.
        let new = fixture("new");
        let res = new
            .iter()
            .find(|l| l["msg"]["result"]["configOptions"].is_array())
            .unwrap();
        let config = res["msg"]["result"]["configOptions"]
            .as_array()
            .unwrap()
            .clone();
        let avail = available_pairs(&res["msg"]["result"]["models"]);
        assert_eq!(
            option_current(&config, "model").as_deref(),
            Some("gemini-4-neon")
        );
        assert_eq!(
            option_current(&config, "thought_level").as_deref(),
            Some("high")
        );
        let r = |m: &str, e: Option<&str>| resolve_model(&config, &avail, m, e);
        assert_eq!(
            r("gemini-3.8-flash", Some("low")),
            Some(("gemini-3.8-flash".into(), Some("low".into())))
        );
        assert_eq!(
            r("claude-sonnet-5-5-low", None),
            Some(("claude-sonnet-5-5".into(), Some("low".into())))
        );
        assert_eq!(
            r("Gemini 4 Neon (XHigh)", None),
            Some(("gemini-4-neon".into(), Some("xhigh".into())))
        );
        assert_eq!(
            r("gpt-oss-120b", Some("medium")),
            Some(("gpt-oss-120b-medium".into(), None))
        );
        assert_eq!(
            r("gpt-oss-120b-medium", None),
            Some(("gpt-oss-120b-medium".into(), None))
        );
        assert_eq!(r("no-such-model", None), None);
        let grouped = group_models(&avail);
        assert!(grouped
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "claude-opus-5-5"
                && m["supportedEffortLevels"] == json!(["low", "medium", "high"])));
        assert_eq!(acp_mode("acceptEdits"), Some("accept-edits"));
        assert_eq!(mode_from_acp("accept-edits"), Some("acceptEdits"));
        assert_eq!(acp_mode("bypassPermissions"), None);
    }
}

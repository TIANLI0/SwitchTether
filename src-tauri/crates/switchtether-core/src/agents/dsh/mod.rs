//! DeepSeek Harness (`dsh`) sessions, read-only.
//!
//! Layout: `$DSH_HOME/sessions/<project>/<session dir>/session.vN.jsonl[.zstd]`; the highest
//! version in a directory wins. Compressed logs are sequences of independent zstd frames, so a
//! file can be tailed frame by frame (a half-written last frame waits for the next read).
//! The first record is a header `{type:"session", id, cwd, parentSession?, delegationDepth?,
//! origin?}`; a sub-agent is a session of its own whose header points to its parent.
//!
//! Records are mapped to the normal agent events (docs/PROTOCOL.md §10) the same way the
//! Claude Code and Codex parsers do, so the phone renders them with the same components.
//! Copies with `surfaceOp.op == "replace"` only rewrite what the model sees (compaction) and are
//! skipped, as is model-only injected context.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::model::EventDraft;

pub mod attached;
pub mod managed;

/// Upper bound of decompressed bytes read from one session log.
pub const MAX_DECODED: usize = 64 * 1024 * 1024;

pub fn dsh_home() -> PathBuf {
    if let Some(d) = std::env::var_os("DSH_HOME") {
        return PathBuf::from(d);
    }
    dirs::home_dir().unwrap_or_default().join(".dsh")
}

pub fn sessions_root() -> PathBuf {
    dsh_home().join("sessions")
}

/// Decodes the complete zstd frames at the start of `buf`; returns the decoded bytes and how
/// many input bytes they used (a trailing partial frame is left for later).
pub fn decode_frames(buf: &[u8]) -> (Vec<u8>, usize) {
    let mut out = Vec::new();
    let mut offset = 0;
    while offset < buf.len() {
        let frame = &buf[offset..];
        let Ok(size) = zstd::zstd_safe::find_frame_compressed_size(frame) else {
            break; // incomplete (still being written) or not zstd
        };
        if size == 0 || size > frame.len() {
            break;
        }
        match zstd::stream::read::Decoder::new(&frame[..size]) {
            Ok(d) => {
                let room = MAX_DECODED.saturating_sub(out.len()) as u64;
                if d.take(room).read_to_end(&mut out).is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
        offset += size;
        if out.len() >= MAX_DECODED {
            break;
        }
    }
    (out, offset)
}

/// The log of a session directory: highest `session.vN.jsonl[.zstd]`, else `session.jsonl[.zstd]`.
pub fn session_file(dir: &Path) -> Option<PathBuf> {
    let mut best: Option<(u32, PathBuf)> = None;
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let Some(rest) = name.strip_prefix("session") else {
            continue;
        };
        let stem = rest
            .strip_suffix(".jsonl.zstd")
            .or_else(|| rest.strip_suffix(".jsonl"));
        let Some(stem) = stem else { continue };
        let v = if stem.is_empty() {
            0
        } else if let Some(n) = stem.strip_prefix(".v").and_then(|n| n.parse::<u32>().ok()) {
            n
        } else {
            continue;
        };
        if best.as_ref().is_none_or(|(bv, _)| v > *bv) {
            best = Some((v, e.path()));
        }
    }
    best.map(|(_, p)| p)
}

type DshFileStamp = (Option<std::time::SystemTime>, u64);
type HeaderCacheMap = std::collections::HashMap<PathBuf, (DshFileStamp, Option<Value>)>;
type ChildSummaryCacheMap =
    std::collections::HashMap<PathBuf, (DshFileStamp, (Option<String>, bool))>;

fn dsh_file_stamp(path: &Path) -> Option<DshFileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok(), meta.len()))
}

static HEADER_CACHE: std::sync::LazyLock<parking_lot::Mutex<HeaderCacheMap>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

static CHILD_SUMMARY_CACHE: std::sync::LazyLock<parking_lot::Mutex<ChildSummaryCacheMap>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

/// First record of a session log (the header), decoding only what is needed (cached by file stamp).
pub fn read_header(path: &Path) -> Option<Value> {
    let stamp = dsh_file_stamp(path)?;
    if let Some((cached_stamp, val)) = HEADER_CACHE.lock().get(path) {
        if *cached_stamp == stamp {
            return val.clone();
        }
    }
    let parsed = read_header_uncached(path);
    let mut cache = HEADER_CACHE.lock();
    if cache.len() > 4096 {
        cache.clear();
    }
    cache.insert(path.to_path_buf(), (stamp, parsed.clone()));
    parsed
}

fn read_header_uncached(path: &Path) -> Option<Value> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut buf = vec![0u8; 256 * 1024];
    let n = f.read(&mut buf).ok()?;
    buf.truncate(n);
    let text = if path.extension().is_some_and(|e| e == "zstd") {
        let mut d = zstd::stream::read::Decoder::new(&buf[..]).ok()?;
        let mut out = vec![0u8; 64 * 1024];
        let mut got = 0;
        while got < out.len() {
            match d.read(&mut out[got..]) {
                Ok(0) => break,
                Ok(k) => {
                    got += k;
                    if out[..got].contains(&b'\n') {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        out.truncate(got);
        out
    } else {
        buf
    };
    let line = text.split(|b| *b == b'\n').next()?;
    let v: Value = serde_json::from_slice(line).ok()?;
    (v.get("type").and_then(Value::as_str) == Some("session")).then_some(v)
}

/// Session directory of a session id (directories are named `<id>` or `session-<id>`).
pub fn find_session_dir(id: &str) -> Option<PathBuf> {
    if id.is_empty() || id.contains(['/', '\\']) || id.contains("..") {
        return None;
    }
    for project in std::fs::read_dir(sessions_root()).ok()?.flatten() {
        for name in [id.to_string(), format!("session-{id}")] {
            let d = project.path().join(&name);
            if d.is_dir() {
                return Some(d);
            }
        }
    }
    None
}

/// Session ids appear both as `<uuid>` and `session-<uuid>` (directory names, `parentSession`).
pub fn norm_id(id: &str) -> &str {
    id.strip_prefix("session-").unwrap_or(id)
}

/// A dsh sub-agent: a session whose header names its parent.
#[derive(Debug, Clone)]
pub struct DshChild {
    pub id: String,
    pub parent: String,
    pub path: PathBuf,
    pub depth: u64,
    pub modified_ms: Option<u64>,
}

/// Every sub-agent session under the same project directory as the session in `dir`
/// (descendants at any depth; the tree is built from `parent`).
pub fn descendants(dir: &Path, root_id: &str) -> Vec<DshChild> {
    let Some(project) = dir.parent() else {
        return Vec::new();
    };
    let mut all = Vec::new();
    let Ok(rd) = std::fs::read_dir(project) else {
        return Vec::new();
    };
    for e in rd.flatten().take(5_000) {
        let p = e.path();
        if !p.is_dir() || p == dir {
            continue;
        }
        let Some(file) = session_file(&p) else {
            continue;
        };
        let Some(h) = read_header(&file) else {
            continue;
        };
        let Some(parent) = h.get("parentSession").and_then(Value::as_str) else {
            continue;
        };
        let Some(id) = h.get("id").and_then(Value::as_str) else {
            continue;
        };
        let modified_ms = std::fs::metadata(&file)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64);
        all.push(DshChild {
            id: norm_id(id).to_string(),
            parent: norm_id(parent).to_string(),
            path: file,
            depth: h
                .get("delegationDepth")
                .and_then(Value::as_u64)
                .unwrap_or(1),
            modified_ms,
        });
    }
    // Keep only the descendants of `root_id`.
    let mut keep: Vec<DshChild> = Vec::new();
    let mut frontier = vec![norm_id(root_id).to_string()];
    while let Some(p) = frontier.pop() {
        for c in all.iter().filter(|c| c.parent == p) {
            if keep.iter().any(|k| k.id == c.id) {
                continue;
            }
            frontier.push(c.id.clone());
            keep.push(c.clone());
        }
    }
    keep
}

/// Label of a sub-agent session (its `subagent/descriptor` label, else its title) and whether
/// its last turn has ended. Reads the whole (bounded) log, cached by file stamp.
pub fn child_summary(path: &Path) -> (Option<String>, bool) {
    let Some(stamp) = dsh_file_stamp(path) else {
        return (None, false);
    };
    if let Some((cached_stamp, val)) = CHILD_SUMMARY_CACHE.lock().get(path) {
        if *cached_stamp == stamp {
            return val.clone();
        }
    }
    let parsed = child_summary_uncached(path);
    let mut cache = CHILD_SUMMARY_CACHE.lock();
    if cache.len() > 2048 {
        cache.clear();
    }
    cache.insert(path.to_path_buf(), (stamp, parsed.clone()));
    parsed
}

fn child_summary_uncached(path: &Path) -> (Option<String>, bool) {
    let Ok(bytes) = std::fs::read(path) else {
        return (None, false);
    };
    let text = if path.extension().is_some_and(|e| e == "zstd") {
        decode_frames(&bytes).0
    } else {
        bytes
    };
    let mut label = None;
    let mut title = None;
    let mut open_turn = false;
    for line in text.split(|b| *b == b'\n') {
        let head = &line[..line.len().min(48)];
        if !head.windows(9).any(|w| w == b"\"subagent")
            && !head.windows(9).any(|w| w == b"\"session/")
            && !head.windows(6).any(|w| w == b"\"turn/")
        {
            continue; // only these records matter here: skip parsing the rest
        }
        let Ok(r) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        match r.get("type").and_then(Value::as_str) {
            Some("subagent/descriptor") => {
                label = r
                    .pointer("/data/label")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            }
            Some("session/title") => {
                if let Some(t) = r.get("data").and_then(title_of) {
                    title = Some(t);
                }
            }
            Some("turn/start") => open_turn = true,
            Some("turn/end") => open_turn = false,
            _ => {}
        }
    }
    (label.or(title), !open_turn)
}

pub(crate) fn tool_category_of(name: &str) -> &'static str {
    tool_category(name)
}

fn tool_category(name: &str) -> &'static str {
    match name {
        "pwsh" | "bash" | "shell" | "terminal" | "run_code" | "job_output" | "job_kill" => "shell",
        "edit" | "str_replace" | "str_replace_editor" | "apply_patch" => "edit",
        "write" => "write",
        "read" | "read_image" | "present" => "read",
        "grep" | "glob" | "ls" | "session_query" => "search",
        "web_search" | "web_fetch" => "web",
        "ask_user_question" => "question",
        "todo" | "todo_write" | "create_goal" | "update_goal" | "get_goal" => "todo",
        n if n.starts_with("subagent")
            || matches!(
                n,
                "send_message" | "list_agents" | "wait_agents" | "close_agent"
            ) =>
        {
            "task"
        }
        n if n.starts_with("mcp") => "mcp",
        _ => "other",
    }
}

fn parse_args(raw: &Value) -> Value {
    let mut value = match raw {
        Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| json!({ "raw": s })),
        other => other.clone(),
    };
    crate::redact::redact_json(&mut value);
    fn redact_strings(value: &mut Value) {
        match value {
            Value::Object(fields) => {
                for (key, value) in fields {
                    // Opaque native tool and agent IDs are required for navigation.
                    if key != "id" && !key.ends_with("Id") && !key.ends_with("_id") {
                        redact_strings(value);
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(redact_strings),
            Value::String(text) => *text = crate::redact::redact_text(text),
            _ => {}
        }
    }
    redact_strings(&mut value);
    value
}

fn tool_title(name: &str, input: &Value) -> String {
    let s = |k: &str| input.get(k).and_then(Value::as_str).map(str::to_string);
    let t = match name {
        "pwsh" | "bash" | "shell" | "terminal" => s("command").or_else(|| s("description")),
        "run_code" => s("description")
            .or_else(|| s("label"))
            .or_else(|| s("code").map(|c| c.lines().next().unwrap_or_default().to_string())),
        "read" | "edit" | "write" | "read_image" | "str_replace_editor" => {
            s("path").or_else(|| s("file_path")).or_else(|| s("file"))
        }
        "grep" => s("pattern").map(|p| format!("grep {p}")),
        "glob" => s("pattern"),
        "web_search" => s("query"),
        "web_fetch" => s("url"),
        _ => s("label")
            .or_else(|| s("description"))
            .or_else(|| s("title"))
            .or_else(|| s("message")),
    };
    let t = t.unwrap_or_else(|| name.to_string());
    let one = t.lines().next().unwrap_or_default();
    let mut out: String = one.chars().take(160).collect();
    if one.chars().count() > 160 || t.lines().nth(1).is_some() {
        out.push('…');
    }
    out
}

fn content_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| match p {
                Value::String(s) => Some(s.clone()),
                Value::Object(_) if p.get("type").and_then(Value::as_str) == Some("text") => {
                    p.get("text").and_then(Value::as_str).map(str::to_string)
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn ts_of(rec: &Value) -> String {
    rec.get("time")
        .or_else(|| rec.get("time0"))
        .and_then(Value::as_i64)
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_else(crate::util::now_rfc3339)
}

fn clip(text: &str, max: usize) -> (String, bool) {
    if text.len() <= max {
        return (text.to_string(), false);
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_string(), true)
}

/// Started-sub-agent ids in a dispatch result ("started subagent <uuid>").
fn started_child(text: &str) -> Option<String> {
    let rest = text.split("subagent ").nth(1)?;
    let id: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    (id.len() >= 8).then_some(id)
}

/// Session-level facts of a dsh log that the session list shows: the conversation title
/// (`session/title`, the latest record wins, as in dsh), model and reasoning effort.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DshMeta {
    /// Title dsh gave the session (fallback, generated or a user rename), redacted.
    pub title: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

impl DshMeta {
    /// Applies one log record; returns whether anything changed.
    pub fn apply(&mut self, rec: &Value) -> bool {
        let before = self.clone();
        let data = rec.get("data").unwrap_or(&Value::Null);
        match rec.get("type").and_then(Value::as_str) {
            Some("session/title") => {
                if let Some(t) = title_of(data) {
                    self.title = Some(t);
                }
            }
            Some("request/header") => {
                self.set_route(data.pointer("/header/config").unwrap_or(&Value::Null))
            }
            Some("model/selection") => self.set_route(data),
            Some("assistant/message") if self.model.is_none() => {
                self.model = data
                    .pointer("/message/source/model")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            _ => {}
        }
        *self != before
    }

    fn set_route(&mut self, v: &Value) {
        if let Some(m) = v.get("model").and_then(Value::as_str) {
            self.model = Some(m.to_string());
        }
        if let Some(e) = v.get("reasoningEffort").and_then(Value::as_str) {
            self.effort = Some(e.to_string());
        }
    }
}

/// Title of a `session/title` record: its first non-empty line, redacted.
fn title_of(data: &Value) -> Option<String> {
    let t = data.get("title").and_then(Value::as_str)?;
    let one = t.lines().find(|l| !l.trim().is_empty())?.trim();
    Some(clip(&crate::redact::redact_text(one), 200).0)
}

/// Whether a raw log line can matter to [`DshMeta`] or the turn state: a cheap pre-filter on
/// the record's leading `type` before JSON parsing (a false positive only costs the parse).
pub fn meta_line(line: &[u8]) -> bool {
    const TYPES: [&[u8]; 7] = [
        b"\"turn/start\"",
        b"\"turn/end\"",
        b"\"session/title\"",
        b"\"request/header\"",
        b"\"model/selection\"",
        b"\"approval/asked\"",
        b"\"approval/decided\"",
    ];
    // dsh writes `{"type":"…",` first; look a little further in case of a reordered writer.
    let head = &line[..line.len().min(48)];
    TYPES.iter().any(|n| head.windows(n.len()).any(|w| w == *n))
}

#[derive(Default)]
pub struct DshParser {
    seen_messages: std::collections::HashSet<String>,
    calls: HashMap<String, DshTool>,
    /// Surface sequence referenced when dsh shortens a tool result in the model context.
    result_calls: HashMap<u64, String>,
    /// child session id -> (event id, data) of sub-agent rows.
    subagents: HashMap<String, (String, Value)>,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub session_id: Option<String>,
    pub parent_session: Option<String>,
    pub model: Option<String>,
    /// A turn started and has not ended (the session is working).
    pub busy: bool,
    /// How the last turn ended (`completed`, `interrupted`, `aborted`, `error`).
    pub last_end: Option<String>,
    /// Title / model / effort from the log; mirrored into `meta_sink` when set.
    pub meta: DshMeta,
    meta_sink: Option<std::sync::Arc<parking_lot::Mutex<DshMeta>>>,
    // ACP may report a turn failure before its durable turn/end reaches the tail.
    acp_errors: Option<managed::PendingTurnErrors>,
    /// The session is controlled through ACP or the bridge plugin, which raise their own
    /// approval cards: approvals recorded in the log are not shown a second time.
    controlled: bool,
    /// Current turn number (`turn/start`).
    turn: Option<u64>,
    /// Approvals asked in the log and not yet decided: id -> (tool, call id, reason).
    asked: HashMap<String, (String, Option<String>, Option<String>)>,
}

struct DshTool {
    event: EventDraft,
    // Foreground shells also register a job. Show it as background work only if
    // requested at launch or if the foreground wait actually timed out.
    job: Option<DshJob>,
}

struct DshJob {
    id: String,
    status: &'static str,
    finished_at: Option<String>,
    summary: Option<String>,
}

impl DshTool {
    fn show_job(&mut self) {
        if let Some(job) = &self.job {
            let data = &mut self.event.data;
            data["background"] = json!(true);
            data["taskId"] = json!(job.id);
            data["status"] = json!(job.status);
            data["finishedAt"] = json!(job.finished_at);
            data["backgroundSummary"] = json!(job.summary);
        }
    }
}

/// Rolling status event of a session (hidden from the timeline, drives busy / idle).
pub const ROLLING_STATUS_ID: &str = "status:current";

/// How a `turn/end` record ended the turn: `completed`, `interrupted`, `aborted` (stopped by the
/// user: `{"kind":"aborted","reason":{"kind":"user"}}`) or `error` (e.g. a 402 quota error).
pub fn turn_end_kind(data: &Value) -> String {
    data.pointer("/reason/kind")
        .and_then(Value::as_str)
        .unwrap_or("completed")
        .to_string()
}

/// The session log's rolling status says a turn is running (see [`DshParser`]).
pub fn log_turn_running(log: &parking_lot::Mutex<crate::agents::store::SessionLog>) -> bool {
    log.lock()
        .get(ROLLING_STATUS_ID)
        .and_then(|e| e.data.get("state").and_then(Value::as_str))
        == Some("running")
}

/// A stop by the user or the host, as opposed to a finished or failed turn.
pub fn is_stopped(kind: &str) -> bool {
    matches!(kind, "interrupted" | "aborted" | "cancelled")
}

impl DshParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Parser of a session SwitchTether controls (managed over ACP or attached through the
    /// bridge plugin): title, model and effort are mirrored into `sink`.
    pub fn controlled(sink: std::sync::Arc<parking_lot::Mutex<DshMeta>>) -> Self {
        Self {
            meta_sink: Some(sink),
            controlled: true,
            ..Self::default()
        }
    }

    pub fn feed(&mut self, rec: &Value) -> Vec<EventDraft> {
        if rec["type"] == "tool/result" {
            if let (Some(seq), Some(call)) = (
                rec["seq"].as_u64(),
                rec.pointer("/data/message/toolCallId")
                    .and_then(Value::as_str),
            ) {
                self.result_calls.insert(seq, call.to_owned());
            }
        }
        if rec.pointer("/surfaceOp/op").and_then(Value::as_str) == Some("replace") {
            return vec![];
        }
        if self.meta.apply(rec) {
            if self.meta.title.is_some() {
                self.title = self.meta.title.clone();
            }
            if self.meta.model.is_some() {
                self.model = self.meta.model.clone();
            }
            if let Some(sink) = &self.meta_sink {
                *sink.lock() = self.meta.clone();
            }
        }
        let ts = ts_of(rec);
        let data = rec.get("data").cloned().unwrap_or(Value::Null);
        match rec.get("type").and_then(Value::as_str).unwrap_or_default() {
            "session" => {
                self.session_id = rec.get("id").and_then(Value::as_str).map(str::to_string);
                self.cwd = rec.get("cwd").and_then(Value::as_str).map(str::to_string);
                self.parent_session = rec
                    .get("parentSession")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                vec![]
            }
            // Title, model and effort were taken by `DshMeta::apply` above.
            "session/title" | "request/header" | "model/selection" => vec![],
            "turn/start" => {
                self.busy = true;
                self.turn = data.get("turn").and_then(Value::as_u64);
                vec![EventDraft::new(
                    ROLLING_STATUS_ID,
                    "status",
                    ts,
                    json!({ "state": "running" }),
                )]
            }
            "turn/end" => {
                self.busy = false;
                let kind = turn_end_kind(&data);
                let seq = rec.get("seq").and_then(Value::as_u64).unwrap_or(0);
                let turn = data.get("turn").and_then(Value::as_u64);
                let mut out = vec![EventDraft::new(
                    ROLLING_STATUS_ID,
                    "status",
                    ts.clone(),
                    json!({ "state": "idle", "endedAs": kind }),
                )];
                if is_stopped(&kind) {
                    out.push(EventDraft::new(
                        format!("turn-end:{seq}"),
                        "status",
                        ts.clone(),
                        json!({ "state": "interrupted", "turn": turn }),
                    ));
                } else if kind == "error" {
                    let message = data
                        .pointer("/reason/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("the turn failed")
                        .to_string();
                    let message = crate::redact::redact_text(&message);
                    let pending = self.acp_errors.as_ref().and_then(|errors| {
                        let time = rec["time"].as_i64()?;
                        let mut errors = errors.lock();
                        let at = errors.iter().position(|e| {
                            e.message == message && e.sent <= time && time <= e.received
                        })?;
                        errors.remove(at)
                    });
                    out.push(EventDraft::new(
                        pending.map_or_else(|| format!("turn-end:{seq}"), |e| e.id),
                        "error",
                        ts.clone(),
                        json!({
                            "message": message,
                            "code": data.pointer("/reason/error/code"),
                            "turn": turn,
                        }),
                    ));
                }
                if is_stopped(&kind) || kind == "error" {
                    for call in self.calls.values_mut().filter(|c| {
                        c.event.data["status"] == "running" && c.event.data["background"] != true
                    }) {
                        call.event.data["status"] = json!("interrupted");
                        out.push(call.event.clone());
                    }
                }
                self.last_end = Some(kind);
                // Approvals still open when the turn ended were withdrawn.
                let open: Vec<_> = self.asked.drain().collect();
                for (id, (tool, call, reason)) in open {
                    out.push(approval_card(&id, &tool, call, reason, "cancelled", &ts));
                }
                out
            }
            "user/message" => self.user_message(&data, &ts),
            "assistant/message" => {
                let mut out = self.assistant_message(&data, &ts);
                out.extend(self.usage(&data, &ts));
                out
            }
            "tool/call" => self.tool_call(
                data.get("callId")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                data.get("name").and_then(Value::as_str).unwrap_or_default(),
                data.get("arguments").unwrap_or(&Value::Null),
                None,
                &ts,
            ),
            // `code` dispatch: the same nesting from the older code-mode executor.
            "tool/ptc-dispatch-start" | "tool/code-dispatch-start" => self.tool_call(
                data.get("subCallId")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                data.get("name").and_then(Value::as_str).unwrap_or_default(),
                data.get("arguments").unwrap_or(&Value::Null),
                data.get("parentCallId").and_then(Value::as_str),
                &ts,
            ),
            "tool/result" => {
                let m = data.get("message").cloned().unwrap_or(Value::Null);
                let call = m
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let err = m.get("isError").and_then(Value::as_bool).unwrap_or(false);
                self.tool_result(
                    &call,
                    err,
                    &content_text(m.get("content").unwrap_or(&Value::Null)),
                    &ts,
                )
            }
            "tool/ptc-dispatch" | "tool/code-dispatch" => {
                let sub = data
                    .get("subCallId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let name = data
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let err = data
                    .get("isError")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let text = content_text(data.get("content").unwrap_or(&Value::Null));
                let mut out = Vec::new();
                if !self.calls.contains_key(&sub) {
                    // No `-start` record (older logs): create the call now.
                    out.extend(self.tool_call(
                        &sub,
                        &name,
                        data.get("arguments").unwrap_or(&Value::Null),
                        data.get("parentCallId").and_then(Value::as_str),
                        &ts,
                    ));
                }
                out.extend(self.tool_result(&sub, err, &text, &ts));
                if name.starts_with("subagent") && !err {
                    if let Some(child) = started_child(&text) {
                        out.extend(self.subagent_row(&child, Some(&sub), None, &ts));
                    }
                }
                out
            }
            "subagent/catalog" => {
                let child = data
                    .get("childId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if child.is_empty() {
                    return vec![];
                }
                let label = data.get("label").and_then(Value::as_str);
                self.subagent_row(child, None, label, &ts)
            }
            "todo/write" => todo_plan(&data, &ts).into_iter().collect(),
            kind @ ("job/registered" | "job/settled") => {
                self.job_update(kind, &data, &ts).into_iter().collect()
            }
            "command/run" => command_run(&data, &ts).into_iter().collect(),
            "command/done" => {
                let text = data.get("text").and_then(Value::as_str).unwrap_or_default();
                if text.trim().is_empty() {
                    return vec![];
                }
                let id = data
                    .get("commandId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let (p, _) = clip(&crate::redact::redact_text(text), 4 * 1024);
                vec![EventDraft::new(
                    format!("cmd:{id}:done"),
                    "system",
                    ts,
                    json!({ "subtype": "command", "text": p }),
                )]
            }
            kind @ ("compaction/start" | "compaction/end") => {
                let Some(id) = data["compactionId"].as_str().filter(|id| !id.is_empty()) else {
                    return vec![];
                };
                let (state, text) = if kind == "compaction/start" {
                    ("running", "Compacting conversation")
                } else if !data["error"].is_null() {
                    ("failed", "Conversation compaction failed")
                } else {
                    ("completed", "Conversation compacted")
                };
                let mut event = EventDraft::new(
                    format!("compact:{id}"),
                    "system",
                    ts,
                    json!({"subtype":if state == "completed" { "compacted" } else { "compaction" },"status":state,"text":text}),
                );
                if let Some(error) = data["error"].as_str() {
                    event.data["detail"] = json!(clip(&crate::redact::redact_text(error), 600).0);
                }
                vec![event]
            }
            "compaction/prune" => {
                let Some(seqs) = data["shadowedSeqs"].as_array() else {
                    return vec![];
                };
                let mut out = Vec::new();
                for seq in seqs.iter().filter_map(Value::as_u64) {
                    if let Some(call) = self
                        .result_calls
                        .get(&seq)
                        .and_then(|id| self.calls.get_mut(id))
                    {
                        call.event.data["contextPruned"] = json!(true);
                        out.push(call.event.clone());
                    }
                }
                out
            }
            "compaction/summary" => {
                let id = data
                    .get("compactionId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let text = content_text(data.get("summary").unwrap_or(&Value::Null));
                let (p, _) = clip(&crate::redact::redact_text(&text), 16 * 1024);
                vec![
                    EventDraft::new(
                        format!("compact:{id}"),
                        "system",
                        ts.clone(),
                        json!({ "subtype": "compacted", "status":"completed", "text": "Conversation compacted" }),
                    ),
                    EventDraft::new(
                        format!("compact:{id}:summary"),
                        "system",
                        ts,
                        json!({ "subtype": "compact_summary", "text": p }),
                    ),
                ]
            }
            "llm/retry" => {
                let id = data
                    .get("retryId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let msg = data
                    .pointer("/failure/message")
                    .and_then(Value::as_str)
                    .unwrap_or("the model request failed");
                let text = match (
                    data.get("retry").and_then(Value::as_u64),
                    data.get("maxRetries").and_then(Value::as_u64),
                ) {
                    (Some(n), Some(max)) => format!("Retrying ({n}/{max}): {msg}"),
                    _ => format!("Retrying: {msg}"),
                };
                vec![EventDraft::new(
                    format!("retry:{id}"),
                    "system",
                    ts,
                    json!({ "subtype": "retry", "text": crate::redact::redact_text(&text) }),
                )]
            }
            "goal/change" => goal_change(rec, &data, &ts).into_iter().collect(),
            "deliverables/presented" => deliverables(rec, &data, &ts).into_iter().collect(),
            "approval/asked" if !self.controlled => {
                let Some(id) = data.get("id").and_then(Value::as_str) else {
                    return vec![];
                };
                let s = |k: &str| data.get(k).and_then(Value::as_str).map(str::to_string);
                self.asked.insert(
                    id.to_string(),
                    (
                        s("toolName").unwrap_or_else(|| "tool".into()),
                        s("callId"),
                        s("reason"),
                    ),
                );
                vec![]
            }
            "approval/decided" if !self.controlled => {
                let Some(id) = data.get("id").and_then(Value::as_str) else {
                    return vec![];
                };
                let Some((tool, call, reason)) = self.asked.remove(id) else {
                    return vec![];
                };
                let outcome = data.get("outcome").and_then(Value::as_str).unwrap_or("");
                vec![approval_card(
                    id,
                    &tool,
                    call,
                    reason,
                    approval_decision(outcome),
                    &ts,
                )]
            }
            _ => vec![],
        }
    }

    /// Token usage of the turn's latest model call (one row per turn, updated in place).
    fn usage(&self, data: &Value, ts: &str) -> Option<EventDraft> {
        let u = data.get("usage").filter(|u| u.is_object())?;
        Some(EventDraft::new(
            format!("dsh-usage-{}", self.turn.unwrap_or(0)),
            "usage",
            ts.to_string(),
            json!({
                "inputTokens": u.get("inputTokens"), "outputTokens": u.get("outputTokens"),
                "cacheReadTokens": u.get("cacheReadTokens"), "cacheWriteTokens": u.get("cacheWriteTokens"),
            }),
        ))
    }

    fn user_message(&mut self, data: &Value, ts: &str) -> Vec<EventDraft> {
        let id = data
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if !id.is_empty() && !self.seen_messages.insert(id.clone()) {
            return vec![];
        }
        let text = content_text(data.get("content").unwrap_or(&Value::Null));
        let image_count = data["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|block| block["type"] == "image")
            .count();
        let kind = data
            .pointer("/source/kind")
            .and_then(Value::as_str)
            .unwrap_or("user");
        let id = if id.is_empty() {
            crate::util::new_id()
        } else {
            id
        };
        match kind {
            "user" if !text.trim().is_empty() || image_count > 0 => {
                if self.title.is_none() && !text.trim().is_empty() {
                    self.title = Some(clip(&crate::redact::redact_text(&text), 120).0);
                }
                let (p, truncated) = clip(&text, 64 * 1024);
                let mut user = EventDraft::new(
                    id,
                    "user_message",
                    ts,
                    json!({ "text": p, "truncated": truncated }),
                );
                if image_count > 0 {
                    user.data["images"] = json!(image_count);
                }
                vec![user]
            }
            "agent-message" => {
                let (p, _) = clip(&text, 4 * 1024);
                vec![EventDraft::new(
                    id,
                    "system",
                    ts,
                    json!({ "subtype": "agent_message", "text": p,
                        "from": data.pointer("/source/senderSessionId") }),
                )]
            }
            // Context the harness injects for the model (time, runtime, skills, goal, …).
            _ => vec![],
        }
    }

    fn assistant_message(&mut self, data: &Value, ts: &str) -> Vec<EventDraft> {
        let m = data.get("message").cloned().unwrap_or(Value::Null);
        let id = m
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if !id.is_empty() && !self.seen_messages.insert(id.clone()) {
            return vec![];
        }
        let id = if id.is_empty() {
            crate::util::new_id()
        } else {
            id
        };
        if let Some(model) = m.pointer("/source/model").and_then(Value::as_str) {
            self.model = Some(model.to_string());
        }
        let mut out = Vec::new();
        for (i, part) in m
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            let text = part.get("text").and_then(Value::as_str).unwrap_or_default();
            match part.get("type").and_then(Value::as_str) {
                Some("text") if !text.trim().is_empty() => {
                    let (p, _) = clip(text, 64 * 1024);
                    out.push(EventDraft::new(
                        format!("{id}:{i}"),
                        "assistant_message",
                        ts,
                        json!({ "text": p, "model": self.model }),
                    ));
                }
                Some("reasoning" | "thinking") if !text.trim().is_empty() => {
                    let (p, _) = clip(text, 32 * 1024);
                    out.push(EventDraft::new(
                        format!("{id}:{i}"),
                        "reasoning",
                        ts,
                        json!({ "text": p }),
                    ));
                }
                _ => {} // tool calls come from their own `tool/call` records
            }
        }
        out
    }

    fn tool_call(
        &mut self,
        call_id: &str,
        name: &str,
        raw_args: &Value,
        parent_call: Option<&str>,
        ts: &str,
    ) -> Vec<EventDraft> {
        if call_id.is_empty() {
            return vec![];
        }
        let input = parse_args(raw_args);
        let data = json!({
            "callId": call_id,
            "name": name,
            "title": tool_title(name, &input),
            "category": tool_category(name),
            "input": input,
            "status": "running",
        });
        let id = format!("tc:{call_id}");
        let mut d = EventDraft::new(id, "tool_call", ts.to_string(), data);
        d.parent_id = parent_call.map(|p| format!("tc:{p}"));
        self.calls.insert(
            call_id.to_owned(),
            DshTool {
                event: d.clone(),
                job: None,
            },
        );
        vec![d]
    }

    fn job_update(&mut self, kind: &str, data: &Value, ts: &str) -> Option<EventDraft> {
        let id = data["jobId"].as_str()?.trim();
        let call = self
            .calls
            .get_mut(data.pointer("/toolCall/callId")?.as_str()?)?;
        if id.is_empty() {
            return None;
        }
        let status = if kind == "job/registered" {
            if call
                .job
                .as_ref()
                .is_some_and(|j| j.id == id && j.finished_at.is_some())
            {
                return None;
            }
            "running"
        } else {
            match data["status"].as_str()? {
                "completed" => "completed",
                "killed" | "cancelled" => "interrupted",
                "failed" => "failed",
                _ => return None,
            }
        };
        call.job = Some(DshJob {
            id: id.to_owned(),
            status,
            finished_at: (status != "running").then(|| {
                data["finishedAt"]
                    .as_i64()
                    .map(crate::util::ms_to_rfc3339)
                    .unwrap_or_else(|| ts.to_owned())
            }),
            summary: data["detail"]
                .as_str()
                .map(|s| clip(&crate::redact::redact_text(s), 600).0),
        });
        if call
            .event
            .data
            .pointer("/input/run_in_background")
            .and_then(Value::as_bool)
            == Some(true)
            || call.event.data["background"] == true
        {
            call.show_job();
            return Some(call.event.clone());
        }
        None
    }

    fn tool_result(
        &mut self,
        call_id: &str,
        is_error: bool,
        text: &str,
        ts: &str,
    ) -> Vec<EventDraft> {
        if call_id.is_empty() {
            return vec![];
        }
        let mut out = Vec::new();
        let parent = self.calls.get(call_id).map(|call| call.event.id.clone());
        if let Some(call) = self.calls.get_mut(call_id) {
            let promoted = text
                .trim_end()
                .strip_suffix(']')
                .and_then(|s| s.rsplit_once("; moved to background job "))
                .map(|(_, id)| id);
            if call.event.data["background"] == true
                || call
                    .job
                    .as_ref()
                    .is_some_and(|j| promoted == Some(j.id.as_str()))
            {
                call.show_job();
            } else {
                call.event.data["status"] = json!(if is_error { "failed" } else { "completed" });
            }
            out.push(call.event.clone());
        }
        let (p, truncated) = clip(text, 16 * 1024);
        let mut r = EventDraft::new(
            format!("res:{call_id}"),
            "tool_result",
            ts.to_string(),
            json!({ "callId": call_id, "isError": is_error, "text": p, "truncated": truncated, "bytes": text.len() }),
        );
        if truncated {
            r.payload = Some(text.to_string());
        }
        r.parent_id = parent;
        out.push(r);
        out
    }

    fn subagent_row(
        &mut self,
        child: &str,
        call: Option<&str>,
        label: Option<&str>,
        ts: &str,
    ) -> Vec<EventDraft> {
        let id = format!("dsh-sa-{child}");
        let entry = self.subagents.entry(child.to_string()).or_insert_with(|| {
            (
                id.clone(),
                json!({ "agentId": child, "status": "running", "background": true }),
            )
        });
        if let Some(l) = label {
            entry.1["description"] = json!(l);
        }
        if let Some(c) = call {
            entry.1["callId"] = json!(c);
        }
        let mut d = EventDraft::new(entry.0.clone(), "subagent", ts.to_string(), entry.1.clone());
        d.parent_id = entry
            .1
            .get("callId")
            .and_then(Value::as_str)
            .map(|c| format!("tc:{c}"));
        vec![d]
    }
}

/// SwitchTether decision of a dsh approval outcome (`allowed-once`, `rejected`, `cancelled`).
fn approval_decision(outcome: &str) -> &'static str {
    match outcome {
        "allowed-once" => "allow",
        o if o.starts_with("allowed") => "allow_session",
        "rejected" => "deny",
        _ => "cancelled",
    }
}

/// An approval recorded in the log of an observed session, shown as answered in dsh.
fn approval_card(
    id: &str,
    tool: &str,
    call: Option<String>,
    reason: Option<String>,
    decision: &str,
    ts: &str,
) -> EventDraft {
    let kind = match tool_category(tool) {
        "shell" => "command",
        "edit" | "write" => "file_change",
        "web" => "network",
        _ => "tool",
    };
    let reason = reason.map(|r| crate::redact::redact_text(&r));
    let mut d = EventDraft::new(
        format!("dsh-approval:{id}"),
        "approval_request",
        ts.to_string(),
        json!({
            "requestId": format!("dsh-log-{id}"), "kind": kind,
            "title": reason.clone().unwrap_or_else(|| tool.to_string()),
            "detail": reason, "toolName": tool, "options": [],
            "resolved": true, "decision": decision, "by": "desktop", "toolUseId": call,
        }),
    );
    d.parent_id = call.map(|c| format!("tc:{c}"));
    d
}

/// A slash command the user ran in dsh (`/permission …`, `/compact`, `/goal …`), shown the way
/// Claude Code's are: as the user's message `/name args`.
fn command_run(data: &Value, ts: &str) -> Option<EventDraft> {
    if data.pointer("/source/kind").and_then(Value::as_str) != Some("user") {
        return None;
    }
    let name = data.get("name").and_then(Value::as_str)?;
    let args = data
        .get("args")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let text = if args.is_empty() {
        format!("/{name}")
    } else {
        format!("/{name} {args}")
    };
    let id = data.get("commandId").and_then(Value::as_str)?;
    Some(EventDraft::new(
        format!("cmd:{id}"),
        "user_message",
        ts,
        json!({ "text": crate::redact::redact_text(&text), "source": "unknown", "truncated": false }),
    ))
}

/// A goal created, blocked, resumed, completed or cleared (`/goal`, `create_goal`).
fn goal_change(rec: &Value, data: &Value, ts: &str) -> Option<EventDraft> {
    let op = data
        .get("operation")
        .and_then(Value::as_str)
        .unwrap_or("update");
    let goal = data.get("goal").cloned().unwrap_or(Value::Null);
    let objective = goal
        .get("objective")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let (objective, cut) = clip(objective, 600);
    let objective = crate::redact::redact_text(&objective);
    let mut text = format!("Goal ({op}): {objective}{}", if cut { "…" } else { "" });
    if let Some(r) = goal
        .pointer("/blockedReason/message")
        .and_then(Value::as_str)
    {
        text.push_str(&format!(
            "\nBlocked: {}",
            crate::redact::redact_text(&clip(r, 600).0)
        ));
    }
    let seq = rec.get("seq").and_then(Value::as_u64)?;
    Some(EventDraft::new(
        format!("goal:{seq}"),
        "system",
        ts,
        json!({
            "subtype": "goal",
            "text": text,
            "goal": { "status": goal.get("phase"), "objective": objective },
        }),
    ))
}

/// Files the agent presented to the user (`present`).
fn deliverables(rec: &Value, data: &Value, ts: &str) -> Option<EventDraft> {
    let files: Vec<String> = data
        .get("files")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|f| {
            let path = f.get("path").and_then(Value::as_str)?;
            Some(match f.get("description").and_then(Value::as_str) {
                Some(d) if !d.trim().is_empty() => format!("{path} — {d}"),
                _ => path.to_string(),
            })
        })
        .collect();
    if files.is_empty() {
        return None;
    }
    let seq = rec.get("seq").and_then(Value::as_u64)?;
    let text = format!("Files presented:\n{}", files.join("\n"));
    let mut d = EventDraft::new(
        format!("deliverables:{seq}"),
        "system",
        ts,
        json!({ "subtype": "info", "text": crate::redact::redact_text(&text) }),
    );
    d.parent_id = data
        .get("callId")
        .and_then(Value::as_str)
        .map(|c| format!("tc:{c}"));
    Some(d)
}

/// The todo list of a `todo/write` record as the session's plan (one row, updated in place).
fn todo_plan(data: &Value, ts: &str) -> Option<EventDraft> {
    let items: Vec<Value> = data
        .get("todos")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|t| {
            let text = t
                .get("content")
                .or_else(|| t.get("activeForm"))
                .and_then(Value::as_str)?;
            let status = match t.get("status").and_then(Value::as_str) {
                Some("completed" | "done") => "completed",
                Some("in_progress") => "in_progress",
                _ => "pending",
            };
            Some(json!({ "text": crate::redact::redact_text(text), "status": status }))
        })
        .collect();
    Some(EventDraft::new(
        "plan",
        "plan",
        ts,
        json!({ "items": items }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_all(p: &mut DshParser, recs: &[Value]) -> Vec<EventDraft> {
        recs.iter().flat_map(|r| p.feed(r)).collect()
    }

    #[test]
    fn background_jobs_follow_the_native_shell_past_its_tool_result() {
        let mut p = DshParser::new();
        let start = |id, background| json!({"type":"tool/ptc-dispatch-start","time":1000,"data":{"parentCallId":"root","subCallId":id,"name":"pwsh","arguments":{"run_in_background":background}}});
        let job = |kind, call, id, status| json!({"type":kind,"time":2000,"data":{"jobId":id,"toolCall":{"callId":call},"status":status,"finishedAt":2000,"detail":"done"}});
        let result = |call, text| json!({"type":"tool/ptc-dispatch","data":{"subCallId":call,"name":"pwsh","content":[{"type":"text","text":text}]}});
        p.feed(&start("bg", true));
        let running = p.feed(&job("job/registered", "bg", "j1", ""));
        let active = &running[0];
        assert_eq!(active.data["background"], true);
        assert_eq!(active.parent_id.as_deref(), Some("tc:root"));
        assert_eq!(
            p.feed(&result("bg", "started job j1"))[0].data["status"],
            "running"
        );
        p.feed(&start("fg", false));
        assert!(p.feed(&job("job/registered", "fg", "j2", "")).is_empty());
        assert!(p
            .feed(&job("job/settled", "fg", "j2", "completed"))
            .is_empty());
        let foreground = p.feed(&result("fg", "ok"));
        assert_eq!(foreground[0].data["status"], "completed");
        assert!(foreground[0].data["background"].is_null());
        p.feed(&start("stopped", false));
        let stop = p.feed(&json!({"type":"turn/end","data":{"reason":{"kind":"aborted"}}}));
        assert!(stop
            .iter()
            .any(|e| e.id == "tc:stopped" && e.data["status"] == "interrupted"));
        assert!(stop.iter().all(|e| e.id != "tc:bg"));
        let settled = p.feed(&job("job/settled", "bg", "j1", "killed"));
        assert_eq!(settled[0].ts, active.ts);
        assert_eq!(settled[0].data["status"], "interrupted");
        assert_eq!(
            settled[0].data["finishedAt"],
            crate::util::ms_to_rfc3339(2000)
        );
        assert!(p.feed(&job("job/registered", "bg", "j1", "")).is_empty());
        assert_eq!(
            p.feed(&result("bg", "started job j1"))[0].data["status"],
            "interrupted"
        );
        p.feed(&start("promoted", false));
        p.feed(&job("job/registered", "promoted", "j3", ""));
        p.feed(&job("job/settled", "promoted", "j3", "failed"));
        let promoted = p.feed(&result(
            "promoted",
            "[still running after 30000ms; moved to background job j3]",
        ));
        assert_eq!(promoted[0].data["taskId"], "j3");
        assert_eq!(promoted[0].data["status"], "failed");
    }

    #[test]
    fn result_pruning_and_job_settlement_update_the_original_phone_card() {
        let expected: Vec<crate::agents::model::AgentEvent> = serde_json::from_str(include_str!(
            "../../../../../../protocol/fixtures/dsh_activity.json"
        ))
        .unwrap();
        let mut parser = DshParser::new();
        let rows = feed_all(
            &mut parser,
            &[
                json!({"type":"tool/call","seq":1,"time":1000,"data":{"callId":"c1","name":"pwsh","arguments":{"command":"Write-Output ok","run_in_background":true}}}),
                json!({"type":"job/registered","seq":2,"data":{"jobId":"j1","toolCall":{"callId":"c1"}}}),
                json!({"type":"tool/result","seq":3,"data":{"message":{"toolCallId":"c1","content":[{"type":"text","text":"full output"}]}}}),
                json!({"type":"job/settled","seq":4,"time":2000,"data":{"jobId":"j1","toolCall":{"callId":"c1"},"status":"completed","finishedAt":2000,"detail":"done"}}),
                json!({"type":"compaction/prune","seq":5,"data":{"shadowedSeqs":[3],"shadowedTokenCount":2000}}),
                json!({"type":"tool/result","seq":6,"surfaceOp":{"op":"replace","startSeq":3,"endSeq":3},"data":{"message":{"toolCallId":"c1","content":[{"type":"text","text":"short"}]}}}),
                json!({"type":"compaction/end","seq":7,"time":3000,"data":{"compactionId":"k1","error":"Provider unavailable"}}),
            ],
        );
        for wire in expected {
            let row = rows.iter().rev().find(|e| e.id == wire.id).unwrap();
            assert_eq!(row.ts, wire.ts);
            assert_eq!(row.data, wire.data);
        }
        let results: Vec<_> = rows.iter().filter(|e| e.kind == "tool_result").collect();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].data["text"], "full output");
    }

    #[test]
    fn compaction_lifecycle_preserves_its_summary_and_failure_reason() {
        let mut p = DshParser::new();
        let events = feed_all(
            &mut p,
            &[
                json!({"type":"compaction/start","data":{"compactionId":"k1"}}),
                json!({"type":"compaction/summary","data":{"compactionId":"k1","summary":[{"type":"text","text":"summary"}]}}),
                json!({"type":"compaction/end","data":{"compactionId":"k1"}}),
                json!({"type":"compaction/start","data":{"compactionId":"k2"}}),
                json!({"type":"compaction/end","data":{"compactionId":"k2","error":"API_KEY=private failed"}}),
            ],
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| e.id == "compact:k1")
                .map(|e| &e.data["status"])
                .collect::<Vec<_>>(),
            ["running", "completed", "completed"]
        );
        assert!(events
            .iter()
            .any(|e| e.id == "compact:k1:summary" && e.data["text"] == "summary"));
        let failed = events.last().unwrap();
        assert_eq!(failed.id, "compact:k2");
        assert_eq!(failed.data["status"], "failed");
        assert_eq!(failed.data["detail"], "[REDACTED] failed");
    }

    #[test]
    fn records_map_to_agent_events() {
        let mut p = DshParser::new();
        let ev = feed_all(
            &mut p,
            &[
                json!({"type":"session","version":4,"id":"s1","cwd":"D:\\p","createdAt":1}),
                json!({"type":"user/message","seq":1,"time":1792878642440u64,"data":{"id":"u1","role":"user","source":{"kind":"time-context"},"content":[{"type":"text","text":"now is …"}]}}),
                json!({"type":"user/message","seq":2,"time":1792878642441u64,"data":{"id":"u2","role":"user","source":{"kind":"user"},"content":[{"type":"text","text":"Fix the build"}]}}),
                json!({"type":"assistant/message","seq":3,"time":1792878644166u64,"data":{"message":{"id":"a1","role":"assistant","source":{"model":"deepseek-flash"},"content":[{"type":"reasoning","text":"think"},{"type":"text","text":"On it."},{"type":"tool-call","id":"c1","name":"run_code","arguments":"{}"}]}}}),
                json!({"type":"tool/call","seq":4,"time":1792878644167u64,"data":{"callId":"c1","name":"run_code","arguments":"{\"description\":\"build\"}"}}),
                json!({"type":"tool/ptc-dispatch-start","seq":5,"time":1792878644168u64,"data":{"rootCallId":"c1","parentCallId":"c1","subCallId":"c1:ptc:1","name":"pwsh","arguments":{"command":"cargo build"}}}),
                json!({"type":"tool/ptc-dispatch","seq":6,"time":1792878644169u64,"data":{"rootCallId":"c1","parentCallId":"c1","subCallId":"c1:ptc:1","name":"pwsh","arguments":{"command":"cargo build"},"isError":false,"content":[{"type":"text","text":"ok"}]}}),
                json!({"type":"tool/ptc-dispatch","seq":7,"time":1792878644170u64,"data":{"rootCallId":"c1","parentCallId":"c1","subCallId":"c1:ptc:2","name":"subagent_fork","arguments":"{}","isError":false,"content":[{"type":"text","text":"started subagent fcb82824-0293-4586-a9f3-202088ccc35a"}]}}),
                json!({"type":"subagent/catalog","seq":8,"time":1792878644171u64,"data":{"childId":"fcb82824-0293-4586-a9f3-202088ccc35a","label":"Fix LE Audio","mode":"continuable"}}),
                json!({"type":"tool/result","seq":9,"time":1792878645629u64,"data":{"message":{"role":"tool","toolCallId":"c1","content":[{"type":"text","text":"done"}],"isError":false,"id":"r1"}}}),
                json!({"type":"assistant/message","seq":10,"time":1,"surfaceOp":{"op":"replace","startSeq":1,"endSeq":3},"data":{"message":{"id":"x","content":[{"type":"text","text":"summary"}]}}}),
            ],
        );
        let kinds: Vec<_> = ev.iter().map(|e| e.kind).collect();
        assert_eq!(
            kinds.iter().filter(|k| **k == "user_message").count(),
            1,
            "injected context is hidden"
        );
        assert!(kinds.contains(&"reasoning") && kinds.contains(&"assistant_message"));
        let nested = ev.iter().find(|e| e.id == "tc:c1:ptc:1").unwrap();
        assert_eq!(nested.parent_id.as_deref(), Some("tc:c1"));
        assert_eq!(nested.data["category"], "shell");
        let sa: Vec<_> = ev.iter().filter(|e| e.kind == "subagent").collect();
        let last = sa.last().unwrap();
        assert_eq!(last.data["agentId"], "fcb82824-0293-4586-a9f3-202088ccc35a");
        assert_eq!(last.data["description"], "Fix LE Audio");
        assert_eq!(last.parent_id.as_deref(), Some("tc:c1:ptc:2"));
        let done = ev.iter().rev().find(|e| e.id == "tc:c1").unwrap();
        assert_eq!(done.data["status"], "completed");
        assert!(
            !ev.iter()
                .any(|e| e.data.get("text").and_then(Value::as_str) == Some("summary")),
            "replace copies skipped"
        );
        assert_eq!(p.title.as_deref(), Some("Fix the build"));
    }

    #[test]
    fn every_turn_end_kind_is_reported() {
        let mut p = DshParser::new();
        let start = json!({"type":"turn/start","seq":1,"time":1});
        let end = |seq: u64, reason: Value| json!({"type":"turn/end","seq":seq,"time":2,"data":{"turn":1,"reason":reason}});
        let rolling = |d: &[EventDraft]| {
            d.iter()
                .find(|e| e.id == ROLLING_STATUS_ID)
                .map(|e| e.data["state"].as_str().unwrap().to_string())
        };
        assert_eq!(rolling(&p.feed(&start)).as_deref(), Some("running"));
        assert!(p.busy);
        // Stopped by the user in dsh ("aborted"), the case that used to stay "running".
        let d = p.feed(&end(2, json!({"kind":"aborted","reason":{"kind":"user"}})));
        assert!(!p.busy);
        assert_eq!(rolling(&d).as_deref(), Some("idle"));
        assert!(d
            .iter()
            .any(|e| e.kind == "status" && e.data["state"] == "interrupted"));
        p.feed(&start);
        let d = p.feed(&end(3, json!({"kind":"interrupted"})));
        assert!(d
            .iter()
            .any(|e| e.kind == "status" && e.data["state"] == "interrupted"));
        p.feed(&start);
        let d = p.feed(&end(4, json!({"kind":"error","error":{"message":"Insufficient Balance","code":"QUOTA","status":402}})));
        let err = d.iter().find(|e| e.kind == "error").expect("error row");
        assert_eq!(err.data["message"], "Insufficient Balance");
        assert_eq!(p.last_end.as_deref(), Some("error"));
        p.feed(&start);
        let d = p.feed(&end(5, json!({"kind":"completed"})));
        assert_eq!(
            d.len(),
            1,
            "a completed turn adds no row, only the rolling status"
        );
        assert_eq!(rolling(&d).as_deref(), Some("idle"));
    }

    #[test]
    fn dsh_title_model_and_effort_follow_the_log() {
        let sink = std::sync::Arc::new(parking_lot::Mutex::new(DshMeta::default()));
        let mut p = DshParser::controlled(sink.clone());
        feed_all(
            &mut p,
            &[
                json!({"type":"session","id":"s1","cwd":"/p"}),
                json!({"type":"user/message","seq":1,"time":1,"data":{"id":"u1","source":{"kind":"user"},"content":[{"type":"text","text":"please fix the build of the app"}]}}),
            ],
        );
        // Before dsh names the session: the first prompt.
        assert_eq!(p.title.as_deref(), Some("please fix the build of the app"));
        assert_eq!(sink.lock().title, None);
        feed_all(
            &mut p,
            &[
                json!({"type":"session/title","seq":2,"time":2,"data":{"title":"please fix the build","messageSeqs":[1],"source":{"kind":"fallback"}}}),
                json!({"type":"request/header","seq":3,"time":2,"data":{"header":{"config":{"provider":"deepseek-official","model":"deepseek-flash","reasoningEffort":"high"}}}}),
                json!({"type":"session/title","seq":4,"time":3,"data":{"title":"Fix app build\n","messageSeqs":[1],"source":{"kind":"provider"}}}),
            ],
        );
        assert_eq!(p.title.as_deref(), Some("Fix app build"));
        assert_eq!(
            *sink.lock(),
            DshMeta {
                title: Some("Fix app build".into()),
                model: Some("deepseek-flash".into()),
                effort: Some("high".into()),
            }
        );
        // A rename by the user and a model switch win; a later prompt does not retitle.
        feed_all(
            &mut p,
            &[
                json!({"type":"session/title","seq":5,"time":4,"data":{"title":"Renamed","messageSeqs":[],"source":{"kind":"user"}}}),
                json!({"type":"model/selection","seq":6,"time":4,"data":{"provider":"deepseek-official","model":"deepseek-pro","reasoningEffort":"max"}}),
                json!({"type":"user/message","seq":7,"time":5,"data":{"id":"u2","source":{"kind":"user"},"content":[{"type":"text","text":"next"}]}}),
            ],
        );
        assert_eq!(p.title.as_deref(), Some("Renamed"));
        let m = sink.lock().clone();
        assert_eq!(m.title.as_deref(), Some("Renamed"));
        assert_eq!(m.model.as_deref(), Some("deepseek-pro"));
        assert_eq!(m.effort.as_deref(), Some("max"));
        // The pre-filter lets these records through and skips the bulk of the log.
        assert!(meta_line(br#"{"type":"session/title","seq":4}"#));
        assert!(meta_line(br#"{"type":"turn/end","seq":4}"#));
        assert!(!meta_line(
            br#"{"type":"tool/result","seq":4,"data":{"x":"session/title"}}"#
        ));
        assert!(!meta_line(
            br#"{"type":"session/title-llm-request","seq":4}"#
        ));
    }

    #[test]
    fn other_dsh_records_reach_the_timeline() {
        let mut p = DshParser::new();
        let ev = feed_all(
            &mut p,
            &[
                json!({"type":"turn/start","seq":1,"time":1,"data":{"turn":2}}),
                // Older code-mode executor: nested like PTC dispatches.
                json!({"type":"tool/call","seq":2,"time":1,"data":{"callId":"c1","name":"run_code","arguments":"{}"}}),
                json!({"type":"tool/code-dispatch-start","seq":3,"time":1,"data":{"rootCallId":"c1","parentCallId":"c1","subCallId":"c1:code:1","name":"glob","arguments":{"pattern":"lib/**"}}}),
                json!({"type":"tool/code-dispatch","seq":4,"time":1,"data":{"rootCallId":"c1","parentCallId":"c1","subCallId":"c1:code:1","name":"glob","arguments":{"pattern":"lib/**"},"isError":false,"content":[{"type":"text","text":"a.dart"}]}}),
                json!({"type":"command/run","seq":5,"time":2,"data":{"commandId":"cmd-1","name":"permission","args":" danger-full-access","source":{"kind":"user"}}}),
                json!({"type":"command/done","seq":6,"time":2,"data":{"commandId":"cmd-1","kind":"success","text":"preset danger-full-access"}}),
                json!({"type":"todo/write","seq":7,"time":3,"data":{"todos":[{"content":"Build","status":"completed"},{"content":"Test","status":"in_progress"}]}}),
                json!({"type":"llm/retry","seq":8,"time":3,"data":{"retryId":"r1","retry":1,"maxRetries":5,"failure":{"message":"DeepSeek Messages transport failed","code":"TRANSPORT"}}}),
                json!({"type":"goal/change","seq":9,"time":3,"data":{"operation":"block","goal":{"objective":"Ship it","phase":"blocked","blockedReason":{"code":"model-reported","message":"no device"}}}}),
                json!({"type":"compaction/summary","seq":10,"time":4,"data":{"compactionId":"k1","summary":[{"type":"text","text":"## Summary"}]}}),
                json!({"type":"deliverables/presented","seq":11,"time":4,"data":{"callId":"c1:code:1","files":[{"path":"D:\\p\\out.exe","description":"installer"}]}}),
                json!({"type":"approval/asked","seq":12,"time":5,"data":{"id":"ap1","toolName":"pwsh","callId":"c1:code:1","reason":"escalate sandbox"}}),
                json!({"type":"approval/decided","seq":13,"time":6,"data":{"id":"ap1","outcome":"allowed-once"}}),
                json!({"type":"approval/asked","seq":14,"time":7,"data":{"id":"ap2","toolName":"edit","reason":"write outside"}}),
                json!({"type":"assistant/message","seq":15,"time":8,"data":{"message":{"id":"a1","source":{"model":"deepseek-flash"},"content":[{"type":"text","text":"ok"}]},"usage":{"inputTokens":10,"outputTokens":2,"cacheReadTokens":5}}}),
                json!({"type":"turn/end","seq":16,"time":9,"data":{"turn":2,"reason":{"kind":"interrupted"}}}),
            ],
        );
        let by_id = |id: &str| ev.iter().rev().find(|e| e.id == id).cloned();
        // First emission carries the nesting (the store keeps it on updates).
        let nested = ev
            .iter()
            .find(|e| e.id == "tc:c1:code:1")
            .expect("code call");
        assert_eq!(nested.parent_id.as_deref(), Some("tc:c1"));
        assert_eq!(by_id("tc:c1:code:1").unwrap().data["status"], "completed");
        assert_eq!(
            by_id("cmd:cmd-1").unwrap().data["text"],
            "/permission danger-full-access"
        );
        assert_eq!(by_id("cmd:cmd-1:done").unwrap().data["subtype"], "command");
        let plan = by_id("plan").unwrap();
        assert_eq!(plan.kind, "plan");
        assert_eq!(plan.data["items"][1]["status"], "in_progress");
        assert_eq!(
            by_id("retry:r1").unwrap().data["text"],
            "Retrying (1/5): DeepSeek Messages transport failed"
        );
        let goal = by_id("goal:9").unwrap();
        assert!(goal.data["text"]
            .as_str()
            .unwrap()
            .contains("Blocked: no device"));
        assert_eq!(by_id("compact:k1").unwrap().data["subtype"], "compacted");
        assert_eq!(
            by_id("compact:k1:summary").unwrap().data["text"],
            "## Summary"
        );
        let files = by_id("deliverables:11").unwrap();
        assert_eq!(files.parent_id.as_deref(), Some("tc:c1:code:1"));
        let ap1 = by_id("dsh-approval:ap1").unwrap();
        assert_eq!(ap1.data["resolved"], true);
        assert_eq!(ap1.data["decision"], "allow");
        assert_eq!(ap1.data["kind"], "command");
        // Still open when the turn was stopped: withdrawn.
        assert_eq!(
            by_id("dsh-approval:ap2").unwrap().data["decision"],
            "cancelled"
        );
        let usage = by_id("dsh-usage-2").unwrap();
        assert_eq!(usage.data["inputTokens"], 10);

        // A controlled session gets its approval cards from ACP / the plugin: none from the log.
        let mut c = DshParser::controlled(Default::default());
        let ev = feed_all(
            &mut c,
            &[
                json!({"type":"approval/asked","seq":1,"time":1,"data":{"id":"x","toolName":"pwsh"}}),
                json!({"type":"approval/decided","seq":2,"time":2,"data":{"id":"x","outcome":"rejected"}}),
                json!({"type":"turn/end","seq":3,"time":3,"data":{"turn":1}}),
            ],
        );
        assert!(!ev.iter().any(|e| e.kind == "approval_request"));
    }

    #[test]
    fn frames_decode_and_partial_tail_waits() {
        let a = zstd::encode_all(&b"{\"a\":1}\n"[..], 3).unwrap();
        let b = zstd::encode_all(&b"{\"b\":2}\n"[..], 3).unwrap();
        let mut all = a.clone();
        all.extend_from_slice(&b[..b.len() - 3]); // second frame half written
        let (out, used) = decode_frames(&all);
        assert_eq!(out, b"{\"a\":1}\n");
        assert_eq!(used, a.len());
        all.extend_from_slice(&b[b.len() - 3..]);
        let (out, used) = decode_frames(&all[a.len()..]);
        assert_eq!(out, b"{\"b\":2}\n");
        assert_eq!(used, b.len());
    }

    #[test]
    fn newest_log_version_wins_and_header_is_read() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        std::fs::write(d.join("session.v3.jsonl"), "{}\n").unwrap();
        let v4 = zstd::encode_all(
            &b"{\"type\":\"session\",\"id\":\"s\",\"parentSession\":\"p\"}\n"[..],
            3,
        )
        .unwrap();
        std::fs::write(d.join("session.v4.jsonl.zstd"), v4).unwrap();
        let f = session_file(d).unwrap();
        assert!(f.ends_with("session.v4.jsonl.zstd"));
        assert_eq!(read_header(&f).unwrap()["parentSession"], "p");
    }
}

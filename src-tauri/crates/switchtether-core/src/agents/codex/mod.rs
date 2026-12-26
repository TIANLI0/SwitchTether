//! Codex adapter: rollout observation (read-only).

pub mod commands;
mod desktop;
pub mod managed;
pub mod rollout;

use crate::agents::model::{diff_stats, preview, EventDraft, PREVIEW_LIMIT};
use serde_json::{json, Value};
use std::path::PathBuf;

pub fn codex_home() -> PathBuf {
    if let Some(d) = std::env::var_os("CODEX_HOME") {
        return PathBuf::from(d);
    }
    dirs::home_dir().unwrap_or_default().join(".codex")
}

/// Codex tags its title worker in both app-server thread metadata and rollout headers.
pub fn is_title_thread(metadata: &Value) -> bool {
    ["threadSource", "thread_source"]
        .into_iter()
        .any(|field| metadata[field].as_str() == Some("thread_title"))
}

fn strip_memory_citation(text: &str) -> &str {
    let Some((body, footer)) = text.trim_end().rsplit_once("<oai-mem-citation>") else {
        return text;
    };
    if (body.is_empty() || body.ends_with('\n'))
        && footer.trim_start().starts_with("<citation_entries>")
        && footer.contains("</citation_entries>")
        && footer.ends_with("</oai-mem-citation>")
    {
        body.trim_end()
    } else {
        text
    }
}

/// The app-server and rollout use different spellings for the same user input.
fn user_content(content: &Value) -> (String, Vec<Value>, usize) {
    if let Some(text) = content.as_str() {
        return (text.to_string(), vec![], 0);
    }
    let mut text = Vec::new();
    let mut images = Vec::new();
    let mut image_count = 0;
    let mut inline_budget = 4 * 1024 * 1024;
    for item in content.as_array().into_iter().flatten() {
        let field = |key: &str| item.get(key).and_then(Value::as_str);
        match field("type") {
            Some("image" | "input_image") => {
                image_count += 1;
                let url = field("url").or_else(|| field("image_url"));
                if let Some(url) = url.filter(|url| {
                    url.len() <= inline_budget
                        && url.split_once(";base64,").is_some_and(|(mime, data)| {
                            matches!(
                                mime,
                                "data:image/png"
                                    | "data:image/jpeg"
                                    | "data:image/webp"
                                    | "data:image/gif"
                            ) && !data.is_empty()
                                && data
                                    .bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
                        })
                }) {
                    inline_budget -= url.len();
                    images.push(json!({ "kind": "url", "url": url }));
                }
            }
            Some("localImage" | "local_image") => {
                image_count += 1;
                if let Some(path) = field("path").filter(|p| !p.is_empty()) {
                    images
                        .push(json!({ "kind": "local", "path": crate::redact::redact_text(path) }));
                }
            }
            Some("audio" | "localAudio" | "local_audio" | "input_audio") => {
                // The source may be a signed URL or local recording. Only expose its presence.
                text.push("[Audio]".into());
            }
            Some("skill" | "mention") => {
                if let Some(name) = field("name") {
                    let prefix = if field("type") == Some("skill") {
                        "/"
                    } else {
                        "@"
                    };
                    text.push(format!("{prefix}{name}"));
                }
            }
            _ => text.extend(field("text").map(str::to_string)),
        }
    }
    (text.join("\n"), images, image_count)
}

pub(crate) const GOAL_ID: &str = "goal:current";

pub(crate) fn normalize_goal(raw: &Value) -> Option<Value> {
    let obj = raw.as_object()?;
    let objective = obj
        .get("objective")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let status = match obj
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("active")
    {
        "budget_limited" => "budgetLimited",
        "usage_limited" => "usageLimited",
        other => other,
    };
    let u64_field = |camel: &str, snake: &str| {
        obj.get(camel)
            .or_else(|| obj.get(snake))
            .and_then(Value::as_u64)
    };
    let mut out = serde_json::Map::new();
    out.insert(
        "objective".into(),
        json!(crate::redact::redact_text(objective)),
    );
    out.insert("status".into(), json!(status));
    if let Some(v) = u64_field("tokenBudget", "token_budget") {
        out.insert("tokenBudget".into(), json!(v));
    }
    if let Some(v) = u64_field("tokensUsed", "tokens_used") {
        out.insert("tokensUsed".into(), json!(v));
    }
    if let Some(v) = u64_field("timeUsedSeconds", "time_used_seconds") {
        out.insert("timeUsedSeconds".into(), json!(v));
    }
    if let Some(v) = u64_field("createdAt", "created_at") {
        out.insert("createdAt".into(), json!(v));
    }
    if let Some(v) = u64_field("updatedAt", "updated_at") {
        out.insert("updatedAt".into(), json!(v));
    }
    Some(Value::Object(out))
}

pub(crate) fn goal_event(raw: &Value, ts: &str) -> Option<EventDraft> {
    let goal = normalize_goal(raw)?;
    let status = goal["status"].as_str().unwrap_or("active");
    let objective = goal["objective"].as_str().unwrap_or("");
    let text = format!("Goal ({status}): {objective}");
    Some(EventDraft::new(
        GOAL_ID,
        "system",
        ts,
        json!({ "subtype": "goal", "text": text, "goal": goal }),
    ))
}

pub(crate) fn cleared_goal_event(ts: &str) -> EventDraft {
    EventDraft::new(
        GOAL_ID,
        "system",
        ts,
        json!({ "subtype": "goal", "text": "Goal cleared", "goal": Value::Null }),
    )
}

fn web_search_data(item: &Value, id: &str, done: bool) -> Value {
    let string = |v: &Value, key: &str| v[key].as_str().map(str::to_owned);
    let action = item.get("action");
    let title = string(item, "query")
        .filter(|q| !q.trim().is_empty())
        .or_else(|| {
            action
                .and_then(|a| string(a, "query"))
                .filter(|q| !q.trim().is_empty())
        })
        .or_else(|| {
            action?
                .get("queries")?
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .find(|q| !q.trim().is_empty())
                .map(str::to_owned)
        })
        .or_else(|| {
            action
                .and_then(|a| string(a, "url"))
                .filter(|u| !u.trim().is_empty())
        })
        .or_else(|| {
            action
                .and_then(|a| string(a, "pattern"))
                .filter(|p| !p.trim().is_empty())
        })
        .unwrap_or_else(|| "Web search".into());
    let mut input = serde_json::Map::new();
    if let Some(q) = string(item, "query").filter(|q| !q.trim().is_empty()) {
        input.insert("query".into(), json!(q));
    }
    if let Some(a) = action.filter(|v| !v.is_null()) {
        input.insert("action".into(), a.clone());
    }
    json!({
        "callId": id, "name": "web_search", "title": title,
        "category": "web", "input": Value::Object(input),
        "status": tool_status(item, done),
    })
}

/// Web results are opaque extension objects. Project only public link fields
/// into the phone's existing list-of-links renderer.
fn web_result(item: &Value, id: &str, ts: &str) -> Option<EventDraft> {
    let mut seen = std::collections::HashSet::new();
    let mut links = Vec::new();
    for row in item["results"].as_array()? {
        let Some(url) = row["url"].as_str() else {
            continue;
        };
        let Ok(uri) = url.parse::<http::Uri>() else {
            continue;
        };
        if !matches!(uri.scheme_str(), Some("http" | "https"))
            || uri.host().is_none()
            || uri.authority()?.as_str().contains('@')
            || uri.query().is_some_and(|q| {
                q.split('&').any(|kv| {
                    let key = kv
                        .split('=')
                        .next()
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    crate::redact::is_sensitive_key(&key)
                        || matches!(key.as_str(), "sig" | "signature" | "key" | "code")
                })
            })
            || crate::redact::redact_text(url) != url
            || !seen.insert(url)
        {
            continue;
        }
        let title = row["title"].as_str().map(crate::redact::redact_text);
        links.push(json!({"title":title,"url":url}));
        if links.len() == 30 {
            break;
        }
    }
    if links.is_empty() {
        return None;
    }
    Some(tool_result(
        format!("res:{id}"),
        id,
        ts,
        &Value::Array(links).to_string(),
        false,
    ))
}

/// Only transcript text belongs in tool output. Responses API arrays can also hold
/// screenshots, audio and opaque metadata, even for an ordinary shell invocation.
fn output_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part.as_str().or_else(|| part["text"].as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(_) if value.get("content").is_some() => output_text(&value["content"]),
        Value::Object(_) if value.get("text").is_some() => output_text(&value["text"]),
        Value::Null => String::new(),
        _ => value.to_string(),
    }
}

fn dynamic_events(item: &Value, id: &str, ts: &str, done: bool) -> Vec<EventDraft> {
    let tool = item["tool"].as_str().unwrap_or_default();
    let name = item["namespace"]
        .as_str()
        .filter(|ns| !ns.is_empty())
        .map_or_else(|| tool.to_owned(), |ns| format!("{ns}.{tool}"));
    let status = tool_status(item, done);
    let mut out = vec![EventDraft::new(
        format!("cx-item-{id}"),
        "tool_call",
        ts,
        json!({
            "callId": id, "name": name, "title": tool, "category": "other",
            "input": item.get("arguments"), "status": status,
        }),
    )];
    if done {
        let content = item.get("contentItems").unwrap_or(&item["content_items"]);
        out.push(tool_result(
            format!("res:{id}"),
            id,
            ts,
            &output_text(content),
            status == "failed",
        ));
    }
    out
}

fn tool_status(item: &Value, done: bool) -> &'static str {
    match item.get("status").and_then(Value::as_str) {
        Some("declined" | "denied") => "denied",
        Some("interrupted" | "cancelled" | "canceled") => "interrupted",
        _ if item["success"] == false
            || item
                .get("exitCode")
                .or_else(|| item.get("exit_code"))
                .and_then(Value::as_i64)
                .is_some_and(|code| code != 0) =>
        {
            "failed"
        }
        Some("completed") => "completed",
        Some("failed") => "failed",
        _ if done => "completed",
        _ => "running",
    }
}

fn tool_result(id: String, call_id: &str, ts: &str, text: &str, is_error: bool) -> EventDraft {
    let text = redact_output(text);
    let (shown, truncated) = preview(&text, PREVIEW_LIMIT);
    let mut draft = EventDraft::new(
        id,
        "tool_result",
        ts,
        json!({ "callId": call_id, "isError": is_error, "text": shown,
            "truncated": truncated, "bytes": text.len() }),
    );
    if truncated {
        draft.payload = Some(text);
    }
    draft
}

fn redact_output(text: &str) -> String {
    if text.trim_start().starts_with(['{', '[']) {
        if let Ok(mut value @ (Value::Object(_) | Value::Array(_))) =
            serde_json::from_str::<Value>(text)
        {
            let original = value.clone();
            crate::redact::redact_json(&mut value);
            if value != original {
                return crate::redact::redact_text(&value.to_string());
            }
        }
    }
    crate::redact::redact_text(text)
}

fn redact_event(draft: &mut EventDraft) {
    for field in [
        "text",
        "title",
        "message",
        "detail",
        "command",
        "cwd",
        "diff",
        "explanation",
        "path",
        "oldPath",
        "result",
        "description",
        "summary",
    ] {
        if let Some(text) = draft.data[field].as_str() {
            let text = if field == "text" && draft.kind == "assistant_message" && !draft.streaming {
                strip_memory_citation(text)
            } else {
                text
            };
            draft.data[field] = json!(crate::redact::redact_text(text));
        }
    }
    for field in ["input", "goal", "questions", "items", "files", "imageItems"] {
        if let Some(value) = draft.data.get_mut(field) {
            crate::redact::redact_json(value);
        }
    }
}

/// Codex rollouts store a PathUri while app-server can also send a native path.
fn image_view_data(call_id: &str, path: &str, cwd: Option<&str>, status: &str) -> Value {
    let path = if let Some(uri) = path.strip_prefix("file://") {
        let local = uri.strip_prefix("localhost").unwrap_or(uri);
        local
            .starts_with('/')
            .then_some(local)
            .filter(|s| !s.starts_with("//") && !s.contains(['?', '#']))
            .and_then(|s| percent_encoding::percent_decode_str(s).decode_utf8().ok())
            .map(|s| {
                let bytes = s.as_bytes();
                if bytes.get(1).is_some_and(u8::is_ascii_alphabetic)
                    && bytes.get(2..4) == Some(b":/")
                {
                    s[1..].to_string()
                } else {
                    s.into_owned()
                }
            })
    } else {
        (!path.contains("://") && !path.trim().is_empty()).then(|| commands::resolve(path, cwd))
    };
    let mut data = json!({
        "callId": call_id, "name": "view_image", "category": "read",
        "title": "view_image", "status": status,
    });
    if let Some(path) =
        path.filter(|p| !p.contains(['\0', '\n', '\r']) && crate::redact::redact_text(p) == *p)
    {
        data["title"] = json!(path);
        data["files"] = json!([{ "path": path }]);
    }
    data
}

fn file_change_events(
    event_id: String,
    call_id: &str,
    ts: &str,
    changes: &[Value],
    status: &str,
) -> Vec<EventDraft> {
    let rename_destination = |change: &Value| {
        change
            .pointer("/kind/move_path")
            .and_then(Value::as_str)
            .or_else(|| change.pointer("/kind/movePath").and_then(Value::as_str))
            .or_else(|| change["movePath"].as_str())
            .filter(|p| !p.is_empty())
            .map(str::to_string)
    };
    let paths: Vec<_> = changes
        .iter()
        .filter_map(|c| rename_destination(c).or_else(|| c["path"].as_str().map(str::to_string)))
        .collect();
    let mut drafts = Vec::new();
    if !paths.is_empty() {
        drafts.push(EventDraft::new(
            event_id,
            "tool_call",
            ts,
            json!({
                "callId": call_id, "name": "apply_patch", "category": "edit", "status": status,
                "title": managed::edit_title(&paths),
                "input": { "files": paths },
                "files": paths.iter().map(|p| json!({ "path": p })).collect::<Vec<_>>(),
            }),
        ));
    }
    drafts.extend(changes.iter().enumerate().filter_map(|(i, change)| {
        let path = change["path"].as_str()?;
        let destination = rename_destination(change);
        let diff = change["diff"].as_str().unwrap_or_default();
        let (additions, deletions) = diff_stats(diff);
        let (diff, truncated) = preview(diff, 256 * 1024);
        let kind = match (destination.is_some(), change.pointer("/kind/type").and_then(Value::as_str)) {
            (true, _) => "rename",
            (_, Some("add")) => "add",
            (_, Some("delete")) => "delete",
            _ => "modify",
        };
        Some(EventDraft::new(
            format!("fc:{call_id}:{i}"),
            "file_change",
            ts,
            json!({
                "callId": call_id, "path": destination.as_deref().unwrap_or(path), "change": kind, "diff": diff,
                "oldPath": destination.as_ref().map(|_| path), "additions": additions,
                "deletions": deletions, "truncated": truncated, "status": status,
            }),
        ))
    }));
    drafts
}

fn mcp_events(
    event_id: String,
    result_id: String,
    call_id: &str,
    ts: &str,
    item: &Value,
    done: bool,
) -> Vec<EventDraft> {
    let failed = item.get("error").is_some_and(|v| !v.is_null())
        || item.pointer("/result/isError") == Some(&Value::Bool(true));
    let status = if failed {
        "failed"
    } else {
        tool_status(item, done)
    };
    let server = item["server"].as_str().unwrap_or_default();
    let tool = item["tool"].as_str().unwrap_or_default();
    let mut drafts = vec![EventDraft::new(
        event_id,
        "tool_call",
        ts,
        json!({
            "callId": call_id, "name": format!("mcp__{server}__{tool}"), "title": format!("{server} · {tool}"),
            "category": "mcp", "input": item.get("arguments"), "status": status, "server": server, "tool": tool,
        }),
    )];
    if done {
        drafts.push(tool_result(
            result_id,
            call_id,
            ts,
            &managed::mcp_result_text(item),
            status == "failed",
        ));
    }
    drafts
}

fn review_text(output: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(summary) = output["overall_explanation"].as_str() {
        parts.push(summary.to_string());
    }
    for finding in output["findings"].as_array().into_iter().flatten() {
        let title = finding["title"].as_str().unwrap_or_default();
        let body = finding["body"].as_str().unwrap_or_default();
        let path = finding
            .pointer("/code_location/absolute_file_path")
            .and_then(Value::as_str);
        let line = finding
            .pointer("/code_location/line_range/start")
            .and_then(Value::as_u64);
        let location = match (path, line) {
            (Some(p), Some(n)) => format!("\n`{p}:{n}`"),
            (Some(p), None) => format!("\n`{p}`"),
            _ => String::new(),
        };
        parts.push(format!("**{title}**{location}\n{body}"));
    }
    parts.join("\n\n")
}

/// Project Codex's image result onto the same image items used by the message gallery.
fn generated_image_data(item: &Value) -> Value {
    let string = |keys: &[&str]| {
        keys.iter()
            .filter_map(|key| item.get(key).and_then(Value::as_str))
            .find(|value| !value.trim().is_empty())
    };
    let status = string(&["status"]).unwrap_or("completed");
    let prompt = string(&["revisedPrompt", "revised_prompt"]);
    let path = string(&["savedPath", "saved_path"]);
    let inline =
        string(&["result"]).or_else(|| item.pointer("/image/result").and_then(Value::as_str));
    let images = if let Some(data) = inline.filter(|data| {
        data.len() <= 4 * 1024 * 1024
            && ["iVBORw0KGgo", "/9j/", "UklGR", "R0lGOD"]
                .iter()
                .any(|prefix| data.starts_with(prefix))
            && data
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"+/=".contains(&byte))
    }) {
        let mut image = json!({ "kind": "base64", "data": data });
        if let Some(path) = path {
            image["path"] = json!(crate::redact::redact_text(path));
        }
        vec![image]
    } else if let Some(path) = path {
        vec![json!({ "kind": "local", "path": crate::redact::redact_text(path) })]
    } else {
        vec![]
    };
    let text = match (status, prompt) {
        ("failed" | "interrupted", _) => format!("Image generation ({status})"),
        (_, Some(prompt)) => crate::redact::redact_text(prompt),
        _ => format!("Image generation ({status})"),
    };
    let mut data = json!({ "text": text, "imageItems": images });
    if item["failure"]["type"] == "usageLimitExceeded" {
        data["imageLimitReached"] = json!(true);
        data["resetsAt"] = json!(item["failure"]["resetsAt"].as_i64());
    }
    data
}

/// The name Codex (Desktop, `thread/name/set`, `/rename`) recorded for a thread in
/// `$CODEX_HOME/session_index.jsonl` (`{"id", "thread_name", "updated_at"}` per line, the last line
/// for an id wins). Desktop names a thread with its own model shortly after the first message and
/// writes it here; a thread taken over from Desktop learns it from this file when the name did not
/// pass through the attached connection. Cached on the file's size and modification time.
pub fn indexed_thread_name(thread_id: &str) -> Option<String> {
    use parking_lot::Mutex;
    use std::collections::HashMap;
    use std::sync::OnceLock;
    type Cache = (
        Option<(std::time::SystemTime, u64)>,
        HashMap<String, String>,
    );
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    let path = codex_home().join("session_index.jsonl");
    let meta = std::fs::metadata(&path).ok()?;
    let key = (meta.modified().ok()?, meta.len());
    let cache = CACHE.get_or_init(|| Mutex::new((None, HashMap::new())));
    let mut c = cache.lock();
    if c.0 != Some(key) {
        let text = std::fs::read_to_string(&path).ok()?;
        let mut names = HashMap::new();
        for line in text.lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            let (Some(id), Some(name)) = (
                v.get("id").and_then(|x| x.as_str()),
                v.get("thread_name").and_then(|x| x.as_str()),
            ) else {
                continue;
            };
            if let Some(t) = crate::agents::claude::transcript::clean_title(Some(name.to_string()))
            {
                names.insert(id.to_string(), crate::redact::redact_text(&t));
            }
        }
        *c = (Some(key), names);
    }
    c.1.get(thread_id).cloned()
}

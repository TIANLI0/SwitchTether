//! Public, thread-scoped Codex Desktop display data. Never copy a raw JSON-RPC
//! envelope to the phone: it can include credentials, stdin, media or SDP.
use super::{output_text, redact_output};
use crate::agents::model::{preview, EventDraft, PREVIEW_LIMIT};
use crate::util::new_id;
use serde_json::{json, Value};
use std::collections::HashMap;

/// Deliberately exclude queue metadata, attachment identity keys and payloads.
pub(super) fn list_output(name: &str, response: &Value) -> String {
    let mut lines = Vec::new();
    for item in response["data"].as_array().into_iter().flatten().take(50) {
        let text = match name {
            "queue" => super::user_content(&item["input"]).0,
            "ps" => item["command"].as_str().unwrap_or("Terminal").to_string(),
            "attachments" => item["attachmentType"]
                .as_str()
                .unwrap_or("Attachment")
                .to_string(),
            _ => continue,
        };
        lines.push(format!(
            "{}. {}",
            lines.len() + 1,
            preview(&crate::redact::redact_text(&text), 512).0
        ));
    }
    if lines.is_empty() {
        return match name {
            "queue" => "No queued prompts.",
            "ps" => "No background terminals.",
            _ => "No attachments.",
        }
        .into();
    }
    if !response["nextCursor"].is_null() {
        lines.push("More results in Codex Desktop.".into());
    }
    lines.join("\n")
}

fn field<'a>(p: &'a Value, key: &str, legacy: &str) -> Option<&'a str> {
    p[key].as_str().or_else(|| p[legacy].as_str())
}

/// The same answer can be present in the UI item, a model-facing echo and a
/// later page. Never fall back to the private text of a hidden answer.
pub(super) fn hidden(item: &Value) -> bool {
    let m = &item["moderation"];
    match m["display"]["mode"].as_str() {
        Some("show") => false,
        Some("hide" | "block") => true,
        _ => m["moderated"] == true,
    }
}

pub(super) fn hidden_data() -> Value {
    json!({"text":"This reply is hidden in Codex.","hidden":true})
}

pub(super) fn display_item(item: &Value, ts: &str, done: bool) -> Option<EventDraft> {
    let id = item["id"].as_str().filter(|s| !s.is_empty())?;
    let data = match item["type"].as_str()? {
        "Sleep" | "sleep" => json!({
            "subtype":"codex_sleep", "durationMs":item["durationMs"].as_u64().or_else(||item["duration_ms"].as_u64()),
            "status": if done { "completed" } else { "running" }, "text":"Waiting"
        }),
        "FunctionCallOutput" | "functionCallOutput" if done => {
            // toolResult and unclassified data are the model's copy of a tool result.
            // Only explicitly addressed deliveries are standalone UI messages.
            let kind = match item["kind"].as_str()? {
                "delegation" => "delegation",
                "automation" => "automation",
                _ => return None,
            };
            let text = redact_output(&output_text(&item["output"]));
            let text = super::rollout::user_display_text(&text)?;
            json!({"subtype":"codex_delivery", "deliveryKind":kind,
                "isSteer":item["isSteer"].as_bool().or_else(||item["is_steer"].as_bool()).unwrap_or(false),
                "text":preview(&text,PREVIEW_LIMIT).0})
        }
        _ => return None,
    };
    let mut d = EventDraft::new(format!("cx-item-{id}"), "system", ts, data);
    d.streaming = !done;
    Some(d)
}

pub(super) fn history_notice(
    p: &Value,
    ts: &str,
    current_turn: Option<&str>,
) -> Option<EventDraft> {
    let method = match p["type"].as_str()? {
        "turn_diff" => "turn/diff/updated",
        "model_rerouted" => "model/rerouted",
        "terminal_interaction" => "item/commandExecution/terminalInteraction",
        "guardian_warning" => "guardianWarning",
        "auto_approval_review_started" => "item/autoApprovalReview/started",
        "auto_approval_review_completed" => "item/autoApprovalReview/completed",
        "hook_started" => "hook/started",
        "hook_completed" => "hook/completed",
        "mcp_tool_call_progress" => "item/mcpToolCall/progress",
        "thread_reverted" => "thread/reverted",
        "deprecation_notice" => "deprecationNotice",
        _ => return None,
    };
    if field(p, "turnId", "turn_id").is_none() {
        if let Some(turn) = current_turn {
            let mut with_turn = p.clone();
            with_turn["turnId"] = json!(turn);
            return notice(method, &with_turn, ts);
        }
    }
    notice(method, p, ts)
}

// State changes reuse one row per entity, independently of which thread generated them.
pub(super) fn notice(method: &str, p: &Value, ts: &str) -> Option<EventDraft> {
    let turn = field(p, "turnId", "turn_id").unwrap_or("");
    let item = field(p, "itemId", "call_id").unwrap_or("");
    let message = p["message"].as_str().unwrap_or("");
    let mut id = format!("cx:{method}:{turn}");
    let mut streaming = false;
    let data = match method {
        "turn/diff/updated" => {
            let raw = field(p, "diff", "unified_diff")?;
            let diff = crate::redact::redact_text(raw);
            let (shown, truncated) = preview(&diff, 32 * 1024);
            let (additions, deletions) = super::diff_stats(&diff);
            let mut d = EventDraft::new(
                id,
                "system",
                ts,
                json!({
                    "subtype":"turn_diff", "text":"Turn changes", "diff":shown, "truncated":truncated,
                    "additions":additions, "deletions":deletions
                }),
            );
            if truncated {
                d.payload = Some(diff);
            }
            d.turn_id = (!turn.is_empty()).then(|| turn.to_owned());
            return Some(d);
        }
        "item/commandExecution/terminalInteraction" => {
            // stdin may be a passphrase, or empty when the client polls the terminal.
            if p["stdin"].as_str().is_none_or(str::is_empty) {
                return None;
            }
            id.push(':');
            id.push_str(item);
            json!({"subtype":"terminal_input","text":"Terminal input sent","targetItemId":item})
        }
        "autoApprovalReview/strictReviewRequired" => {
            json!({"subtype":"strict_review","text":"Additional approval review required"})
        }
        "modelProvider/authRecoveryStarted" | "modelProvider/authRecoveryCompleted" => {
            id = format!("cx:auth:{turn}");
            let done = method.ends_with("Completed");
            json!({"subtype":"auth_recovery","status":if done {"completed"} else {"running"},
                "text":if done {"Authentication recovery finished"} else {"Restoring authentication"}})
        }
        "model/safetyBuffering/updated" => {
            let shown = p["showBufferingUi"].as_bool()?;
            json!({"subtype":"safety_buffering","status":if shown {"running"} else {"completed"},
                "text": if shown {"Checking response"} else {"Response check finished"}})
        }
        "mcpServer/startupStatus/updated" | "mcpServer/oauthLogin/completed" => {
            let name = p["name"].as_str()?;
            let status = if method.ends_with("completed") {
                if p["success"] == true {
                    "authenticated"
                } else {
                    "failed"
                }
            } else {
                p["status"].as_str()?
            };
            // Successful startup of every configured server would flood a new thread.
            if method.contains("startupStatus")
                && !matches!(status, "failed" | "cancelled" | "canceled")
            {
                return None;
            }
            id = format!("cx:mcp:{method}:{}", crate::redact::redact_text(name));
            json!({"subtype":"mcp_status","status":status,"text":name})
        }
        "thread/environment/connected" | "thread/environment/disconnected" => {
            id = "cx:environment".to_owned();
            let connected = method.ends_with("/connected");
            json!({"subtype":"environment","connected":connected,
                   "text":if connected {"Environment connected"} else {"Environment disconnected"}})
        }
        "thread/reverted" => json!({"subtype":"reverted","text":"Conversation reverted in Codex"}),
        "thread/archived" | "thread/unarchived" => {
            id = "cx:archive".into();
            let archived = method == "thread/archived";
            json!({"subtype":"archive","archived":archived,"text":if archived {"Conversation archived"} else {"Conversation restored"}})
        }
        "thread/queue/changed" => json!({"subtype":"queue_changed","text":"Message queue updated"}),
        "thread/attachment/updated" => {
            let removed = p["operation"] == "deleted";
            json!({"subtype":"attachment_changed","removed":removed,
                "text":if removed {"Attachment removed"} else {"Attachment added"}})
        }
        "thread/prediction/updated" => {
            // A suggestion is never submitted on behalf of the user.
            let text = p["result"]["text"].as_str()?;
            if text.trim().is_empty() {
                return None;
            }
            json!({"subtype":"suggestion","text":preview(text,2048).0})
        }
        "model/rerouted" => {
            let from = field(p, "fromModel", "from_model")?;
            let to = field(p, "toModel", "to_model")?;
            json!({"subtype":"model_rerouted","text":format!("Model rerouted: {from} → {to}")})
        }
        "item/autoApprovalReview/started" | "item/autoApprovalReview/completed" => {
            let key = field(p, "reviewId", "review_id")
                .or_else(|| field(p, "targetItemId", "target_item_id"))?;
            id = format!("review:{key}");
            streaming = method.ends_with("started");
            let r = &p["review"];
            json!({"subtype":"auto_review","status":r["status"].as_str().unwrap_or(if streaming {"inProgress"} else {"completed"}),
                "text":r["rationale"].as_str().unwrap_or(""), "riskLevel":field(r,"riskLevel","risk_level"),
                "targetItemId":field(p,"targetItemId","target_item_id")})
        }
        "hook/started" | "hook/completed" => {
            let run = &p["run"];
            id = format!("hook:{}", run["id"].as_str()?);
            let text = field(run, "statusMessage", "status_message")
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| output_text(&run["entries"]));
            if text.is_empty() && !matches!(run["status"].as_str(), Some("failed" | "blocked")) {
                return None;
            }
            streaming = method.ends_with("started");
            json!({"subtype":"hook","status":run["status"].as_str(),"text":text,"eventName":field(run,"eventName","event_name")})
        }
        "item/mcpToolCall/progress" => {
            id = format!("cx-res-{item}");
            return Some(super::tool_result(id, item, ts, message, false));
        }
        "warning" | "guardianWarning" | "configWarning" | "deprecationNotice" => {
            id = format!("cx:warning:{}", new_id());
            let text = [
                message,
                p["summary"].as_str().unwrap_or(""),
                p["details"].as_str().unwrap_or(""),
            ]
            .into_iter()
            .filter(|v| !v.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
            if text.is_empty() {
                return None;
            }
            json!({"subtype":"warning","text":text})
        }
        _ => return None,
    };
    let mut d = EventDraft::new(id, "system", ts, data);
    d.streaming = streaming;
    d.turn_id = (!turn.is_empty()).then(|| turn.to_owned());
    Some(d)
}

#[derive(Default)]
pub(super) struct Voice {
    // V1 uses a per-role stream. V2/V3 identify segments by item id.
    segments: HashMap<String, (String, String, String)>,
    canonical: bool,
}

impl Voice {
    fn transcript(
        &mut self,
        key: &str,
        role: &str,
        text: &str,
        append: bool,
        done: bool,
        ts: &str,
    ) -> Option<EventDraft> {
        if !matches!(role, "user" | "assistant") || key.is_empty() {
            return None;
        }
        let (id, _, body) = self.segments.entry(key.to_owned()).or_insert_with(|| {
            (
                if key == role {
                    new_id()
                } else {
                    key.to_owned()
                },
                role.into(),
                String::new(),
            )
        });
        if !append && !text.is_empty() {
            body.clear();
        }
        body.push_str(&preview(text, (64 * 1024usize).saturating_sub(body.len())).0);
        let mut d = EventDraft::new(
            format!("cx-voice-{id}"),
            if role == "user" {
                "user_message"
            } else {
                "assistant_message"
            },
            ts,
            json!({"text":body,"voice":true,"source":"desktop"}),
        );
        d.streaming = !done;
        let empty = body.is_empty();
        if done {
            self.segments.remove(key);
        }
        (!empty).then_some(d)
    }
    pub(super) fn item(&mut self, item: &Value, done: bool, ts: &str) -> Option<EventDraft> {
        let key = item["id"].as_str()?;
        let segment = match item["type"].as_str()? {
            "transcriptSegment" | "transcript_segment" => item,
            "frame" => item["channels"].get("voice_transcript")?,
            _ => return None,
        };
        self.canonical = true;
        self.transcript(
            key,
            segment["role"].as_str()?,
            segment["text"].as_str().unwrap_or(""),
            false,
            done,
            ts,
        )
    }
    pub(super) fn receive(&mut self, method: &str, p: &Value, ts: &str) -> Option<EventDraft> {
        match method {
            "thread/realtime/item/started"
            | "thread/realtime/item/completed"
            | "thread/realtime/itemAdded" => {
                self.item(&p["item"], !method.ends_with("/started"), ts)
            }
            "thread/realtime/item/transcript/delta" => {
                let key = p["itemId"].as_str()?;
                let role = self.segments.get(key)?.1.clone();
                self.transcript(key, &role, p["delta"].as_str()?, true, false, ts)
            }
            "thread/realtime/transcript/delta" | "thread/realtime/transcript/done"
                if !self.canonical =>
            {
                let role = p["role"].as_str()?;
                let done = method.ends_with("/done");
                self.transcript(
                    role,
                    role,
                    p[if done { "text" } else { "delta" }].as_str()?,
                    !done,
                    done,
                    ts,
                )
            }
            "thread/realtime/started" | "thread/realtime/closed" | "thread/realtime/error" => {
                *self = Self::default();
                let status = method.rsplit('/').next()?;
                Some(EventDraft::new(
                    "cx:realtime",
                    "system",
                    ts,
                    json!({
                        "subtype":"realtime","status":status,"text":if status=="error" {"Voice session failed"}else if status=="started" {"Voice session started"}else{"Voice session ended"}
                    }),
                ))
            }
            // Audio transport and WebRTC session descriptions stay in Desktop.
            _ => None,
        }
    }
}

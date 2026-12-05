//! Thread activity that Codex sends both through app-server and in saved rollouts.
use super::{diff_stats, preview, EventDraft};
use serde_json::{json, Value};

pub(in crate::agents) fn queue_entry(input_items: &Value) -> Option<Value> {
    const TEXT_LIMIT: usize = 2048;
    let mut text = String::new();
    let mut media = 0;
    for input in input_items.as_array()? {
        let fragment = match input["type"].as_str() {
            Some("text") => input["text"].as_str(),
            Some("skill" | "mention") => input["name"].as_str(),
            Some("image" | "localImage" | "audio" | "localAudio") => {
                media += 1;
                None
            }
            _ => None,
        };
        if let Some(fragment) = fragment.filter(|s| !s.is_empty() && text.len() < TEXT_LIMIT) {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&preview(fragment, TEXT_LIMIT - text.len()).0);
        }
    }
    let text = crate::redact::redact_text(&crate::redact::redact_config_text(&text));
    Some(json!({"text":text,"attachments":media}))
}

pub(super) const GOAL_ID: &str = "goal:current";

/// Only the user-facing fields travel over the Remote API.
pub(super) fn goal(goal: &Value, ts: &str) -> Option<EventDraft> {
    let objective = crate::redact::redact_text(goal["objective"].as_str()?);
    let status = goal["status"].as_str()?;
    let text = format!("Goal ({status}): {objective}");
    let mut data = json!({ "objective": objective, "status": status });
    for field in [
        "tokenBudget",
        "tokensUsed",
        "timeUsedSeconds",
        "createdAt",
        "updatedAt",
    ] {
        if let Some(number) = goal[field].as_u64() {
            data[field] = json!(number);
        }
    }
    Some(EventDraft::new(
        GOAL_ID,
        "system",
        ts,
        json!({ "subtype": "goal", "text": text, "goal": data }),
    ))
}

pub(super) fn cleared_goal(ts: &str) -> EventDraft {
    EventDraft::new(
        GOAL_ID,
        "system",
        ts,
        json!({ "subtype": "goal", "text": "Goal cleared", "goal": null }),
    )
}

pub(super) fn diff(diff: &str, turn: &str, ts: &str) -> EventDraft {
    let (added, deleted) = diff_stats(diff);
    let (prefix, truncated) = preview(diff, 256 * 1024);
    let mut shown = String::with_capacity(prefix.len());
    for line in prefix.split_inclusive('\n') {
        let body = line.trim_end_matches('\n');
        let marker = body
            .get(..1)
            .filter(|c| matches!(*c, "+" | "-" | " "))
            .unwrap_or("");
        shown.push_str(marker);
        shown.push_str(&crate::redact::redact_text(
            &crate::redact::redact_config_text(&body[marker.len()..]),
        ));
        if line.ends_with('\n') {
            shown.push('\n');
        }
    }
    EventDraft::new(
        format!("cx-turn-diff-{turn}"),
        "system",
        ts,
        json!({
            "subtype": "turn_diff", "text": format!("Turn changes (+{added} −{deleted})"),
            "diff": shown, "additions": added, "deletions": deleted, "truncated": truncated,
        }),
    )
}

pub(super) fn hook(run: &Value, ts: &str) -> Option<EventDraft> {
    let id = run["id"].as_str()?;
    let name = run["eventName"]
        .as_str()
        .or_else(|| run["event_name"].as_str())?;
    let status = run["status"].as_str()?;
    let detail = run["statusMessage"]
        .as_str()
        .or_else(|| run["status_message"].as_str());
    let mut lines: Vec<&str> = detail.into_iter().collect();
    if let Some(entries) = run["entries"].as_array() {
        for entry in entries {
            // Context entries are instructions for the model, not hook output for the user.
            if entry["kind"] != "context" {
                if let Some(text) = entry["text"].as_str().filter(|s| !lines.contains(s)) {
                    lines.push(text);
                }
            }
        }
    }
    let (message, truncated) = preview(
        &crate::redact::redact_text(&lines.join("\n")),
        super::PREVIEW_LIMIT,
    );
    Some(EventDraft::new(
        format!("cx-hook-{id}"),
        "system",
        ts,
        json!({
            "subtype": "hook_run", "text": format!("{name} · {status}"), "name": name, "status": status,
            "detail": message, "truncated": truncated, "durationMs": run.get("durationMs").or(run.get("duration_ms")),
        }),
    ))
}

pub(super) fn voice_transcript(item: &Value, ts: &str, done: bool) -> Option<EventDraft> {
    let id = item["id"].as_str()?;
    let transcript = match item["type"].as_str()? {
        "frame" => item.pointer("/channels/voice_transcript")?,
        "transcriptSegment" | "transcript_segment" => item,
        _ => return None,
    };
    let role = transcript["role"].as_str()?;
    if !matches!(role, "user" | "assistant") {
        return None;
    }
    let text = crate::redact::redact_text(transcript["text"].as_str()?);
    let mut draft = EventDraft::new(
        format!("cx-voice-{id}"),
        "system",
        ts,
        json!({ "subtype": "voice_transcript", "role": role, "text": text }),
    );
    draft.streaming = !done;
    Some(draft)
}

/// Async questions have no pending RPC. Codex associates a normal user message with
/// the original item and question index, including when earlier entries were filtered out.
pub(super) fn async_questions(item: &Value) -> Vec<Value> {
    item["questions"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, q)| {
            let title = q["title"].as_str()?.trim();
            if title.is_empty() {
                return None;
            }
            let options: Vec<String> = q["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(crate::redact::redact_text)
                .collect();
            let mut question =
                json!({ "title": crate::redact::redact_text(title), "options": options });
            let accepts_reply = matches!(item["delivery"].as_str(), None | Some("async"));
            if let Some(id) = item["id"]
                .as_str()
                .filter(|id| accepts_reply && !id.is_empty())
            {
                question["questionItemId"] =
                    json!(json!(["request_user_input_async", id, index]).to_string());
            }
            Some(question)
        })
        .collect()
}

pub(super) fn auth_recovery(p: &Value, turn: &str, ts: &str, done: bool) -> Option<EventDraft> {
    let provider = crate::redact::redact_text(p["provider"].as_str()?);
    let message = crate::redact::redact_text(p["message"].as_str()?);
    let mut draft = EventDraft::new(
        format!("cx-auth-recovery-{turn}"),
        "system",
        ts,
        json!({"subtype":"auth_recovery", "status": if done { "completed" } else { "running" },
               "provider":provider, "text":message}),
    );
    draft.turn_id = Some(turn.to_owned());
    Some(draft)
}

pub(super) fn terminal_input(id: &str, stdin: &str, ts: &str) -> Option<EventDraft> {
    // Empty writes poll the process. Never echo raw stdin (it can contain a password).
    if stdin.is_empty() {
        return None;
    }
    let mut draft = EventDraft::new(
        format!("cx-stdin-{id}"),
        "system",
        ts,
        json!({ "subtype": "terminal_input", "text": "Sent input to the running command" }),
    );
    draft.parent_id = Some(format!("cx-item-{id}"));
    Some(draft)
}

pub(super) fn auto_review(id: &str, review: &Value, ts: &str) -> Option<EventDraft> {
    let status = match review["status"].as_str()? {
        "in_progress" => "inProgress",
        "timed_out" => "timedOut",
        status => status,
    };
    let rationale = crate::redact::redact_text(review["rationale"].as_str().unwrap_or_default());
    Some(EventDraft::new(
        format!("review:{id}"),
        "system",
        ts,
        json!({
            "subtype": "auto_review", "text": format!("Auto review ({status})"), "detail": rationale, "status": status,
        }),
    ))
}

pub(super) fn plan(id: String, params: &Value, ts: &str) -> Option<EventDraft> {
    let items: Vec<Value> = params["plan"]
        .as_array()?
        .iter()
        .map(|step| {
            json!({
                "text": step["step"].as_str().map(crate::redact::redact_text),
                "status": super::managed::plan_status(step.get("status"))
            })
        })
        .collect();
    let mut data = json!({ "items": items });
    if let Some(explanation) = params["explanation"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
    {
        data["explanation"] = json!(crate::redact::redact_text(explanation));
    }
    Some(EventDraft::new(id, "plan", ts, data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::codex::{
        managed::{CodexConn, ManagedCodex},
        rollout::CodexParser,
    };
    use crate::agents::{model::AgentEvent, store::SessionLog};
    use parking_lot::Mutex;
    use std::{path::PathBuf, sync::Arc};

    fn fixture() -> Vec<AgentEvent> {
        serde_json::from_str(include_str!(
            "../../../../../../protocol/fixtures/codex_activity.json"
        ))
        .unwrap()
    }

    #[test]
    fn child_plans_patches_and_errors_stay_with_their_thread() {
        let log = Arc::new(Mutex::new(SessionLog::new("codex:fixture", None)));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let th = ManagedCodex::attached(
            "codex:fixture".into(),
            CodexConn::new(tx, "desktop_app", PathBuf::from(".")),
            "parent".into(),
            PathBuf::from("."),
            log.clone(),
        );
        let msg = json!({"turnId":"t3","plan":[{"step":"Update the adapter","status":"inProgress"}],"explanation":"The mobile tests depend on this change."});
        let expected = fixture()
            .into_iter()
            .find(|e| e.id == "plan:t3@child")
            .unwrap();
        th.on_notification("turn/plan/updated", json!({"turnId":"t3","plan":[]}));
        th.on_subagent_notification("child", "turn/plan/updated", msg.clone());
        let saved = CodexParser::new().feed(&json!({"type":"response_item","payload":{"type":"function_call","name":"update_plan","call_id":"plan","arguments":msg.to_string()}}));
        assert_eq!(
            saved.iter().find(|e| e.kind == "plan").unwrap().data,
            expected.data
        );
        for (thread, path) in [("parent", "root.txt"), ("child", "child.txt")] {
            let params = json!({"turnId":"t3","itemId":"patch","changes":[{"path":path,"kind":{"type":"update"},"diff":"-a\n+b"}]});
            if thread == "child" {
                th.on_subagent_notification(thread, "item/fileChange/patchUpdated", params);
            } else {
                th.on_notification("item/fileChange/patchUpdated", params);
            }
        }
        for retry in [true, true, false] {
            th.on_subagent_notification(
                "child",
                "error",
                json!({"turnId":"t3","error":{"message":"Failed"},"willRetry":retry}),
            );
        }
        let lg = log.lock();
        let plan = lg.get(&expected.id).unwrap();
        assert_eq!(plan.data, expected.data);
        assert_eq!(plan.parent_id, expected.parent_id);
        assert_eq!(lg.get("plan:t3").unwrap().data["items"], json!([]));
        assert_eq!(
            lg.get("fc:patch:0@child").unwrap().data["callId"],
            "patch@child"
        );
        assert_eq!(
            lg.get("fc:patch:0@child").unwrap().data["path"],
            "child.txt"
        );
        assert_eq!(lg.get("fc:patch:0").unwrap().data["path"], "root.txt");
        assert_eq!(
            lg.iter()
                .find(|e| e.kind == "error" && e.parent_id == expected.parent_id)
                .unwrap()
                .turn_id
                .as_deref(),
            Some("t3")
        );
        assert_eq!(
            lg.get("retry:t3@child").unwrap().parent_id,
            expected.parent_id
        );
    }

    #[test]
    fn streamed_voice_and_async_questions_survive_completion_and_replay() {
        let log = Arc::new(Mutex::new(SessionLog::new("codex:voice", None)));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let session = ManagedCodex::attached(
            "codex:voice".into(),
            CodexConn::new(tx, "desktop_app", PathBuf::from(".")),
            "voice".into(),
            PathBuf::from("."),
            log.clone(),
        );
        let mut item = json!({"id":"v1","type":"frame","channels":{"voice_transcript":{"role":"user","text":""}}});
        session.on_notification("thread/realtime/item/started", json!({"item":item}));
        session.on_notification(
            "thread/realtime/item/transcript/delta",
            json!({"itemId":"v1","delta":"Hello"}),
        );
        assert_eq!(log.lock().get("cx-voice-v1").unwrap().data["text"], "Hello");
        item["channels"]["voice_transcript"]["text"] = json!("Hello");
        session.on_notification("thread/realtime/item/completed", json!({"item":item}));
        let live = log.lock().get("cx-voice-v1").unwrap().clone();
        assert!(!live.streaming);
        let expected = fixture();
        assert_eq!(
            live.data,
            expected.iter().find(|e| e.id == live.id).unwrap().data
        );
        let mut parser = CodexParser::new();
        assert_eq!(
            live.data,
            parser.feed(&json!({"type":"realtime_item","payload":item}))[0].data
        );
        let questions = json!([{"title":"Which platform?","options":["Android","Windows"]}]);
        session.on_notification("item/completed", json!({"turnId":"t","item":{"type":"agentMessage","id":"ask","text":"","questions":questions}}));
        let saved = parser.feed(&json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"AgentMessage","id":"ask","content":[],"questions":questions}}}));
        let wire_questions = &expected
            .iter()
            .find(|e| e.id == "cx-item-ask")
            .unwrap()
            .data["questions"];
        assert_eq!(&saved[0].data["questions"], wire_questions);
        let history = parser.feed(&json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"agentMessage","text":"A saved response","id":"plain"}}}));
        assert_eq!(history[0].data["text"], "A saved response");
        let with_gap = async_questions(
            &json!({"id":"ask","delivery":"async","questions":[{},{"title":"Notes?"}]}),
        );
        assert_eq!(
            with_gap[0]["questionItemId"],
            r#"["request_user_input_async","ask",1]"#
        );
        let key = &wire_questions[0]["questionItemId"];
        let body = json!([{"questionItemId":key,"question":"Which platform?","answer":"Android"}]);
        let reply = format!(
            "<send_user_message_question_reply>\n{body}\n</send_user_message_question_reply>"
        );
        let input = json!([{"type":"text","text":reply}]);
        session.on_notification(
            "item/completed",
            json!({"turnId":"t2","item":{"type":"userMessage","id":"reply","content":input}}),
        );
        let replay = parser
            .feed(&json!({"type":"event_msg","payload":{"type":"user_message","message":reply}}));
        let expected_reply = &expected
            .iter()
            .find(|e| e.id == "cx-item-reply")
            .unwrap()
            .data;
        assert_eq!(
            log.lock().get("cx-item-reply").unwrap().data,
            *expected_reply
        );
        assert_eq!(
            replay[0].data["questionAnswers"],
            expected_reply["questionAnswers"]
        );
        assert_eq!(
            log.lock().get("cx-item-ask").unwrap().data["questions"],
            *wire_questions
        );
        assert_eq!(
            log.lock().get("cx-item-ask").unwrap().data,
            expected
                .iter()
                .find(|e| e.id == "cx-item-ask")
                .unwrap()
                .data
        );
        session.on_subagent_notification(
            "child",
            "item/plan/delta",
            json!({"itemId":"ask","turnId":"t","delta":"Run tests"}),
        );
        let plan = log.lock().get("cx-item-ask@child").unwrap().clone();
        assert!(plan.streaming && plan.data["proposedPlan"] == true);
        assert_eq!(plan.parent_id.as_deref(), Some("cx-sa-child"));
        let diff = diff(
            "+API_KEY=private\n-sk-abcdefghijklmnopqrstuvwxyz\n",
            "t",
            "now",
        );
        assert!(!diff.data["diff"].as_str().unwrap().contains("private"));
        assert!(!diff.data["diff"].as_str().unwrap().contains("sk-"));
    }

    #[test]
    fn live_and_saved_activity_match_the_phone_fixture() {
        let fixture = fixture();
        let log = Arc::new(Mutex::new(SessionLog::new("codex:fixture", None)));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let session = ManagedCodex::attached(
            "codex:fixture".into(),
            CodexConn::new(tx, "desktop_app", PathBuf::from(".")),
            "fixture".into(),
            PathBuf::from("."),
            log.clone(),
        );
        let mut parser = CodexParser::new();
        parser.feed(&json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"t1"}}));
        let goal = json!({"threadId":"fixture","objective":"Ship the fix","status":"paused","tokensUsed":250,"tokenBudget":1000,"timeUsedSeconds":65,"createdAt":123,"updatedAt":456});
        let diff = "--- a/a\n+++ b/a\n@@ -1 +1 @@\n-old\n+new\n";
        let run = json!({"id":"h1","eventName":"stop","status":"completed","durationMs":120,"entries":[{"kind":"context","text":"model only"},{"kind":"feedback","text":"Checks passed"}]});
        session.on_notification("thread/goal/cleared", json!({}));
        assert!(log.lock().is_empty());
        session.on_notification(
            "hook/started",
            json!({"run":{"id":"h1","eventName":"stop","status":"running"}}),
        );
        session.on_notification(
            "item/autoApprovalReview/started",
            json!({"reviewId":"r1","review":{"status":"inProgress"}}),
        );
        let records = [
            (
                "thread/goal/updated",
                json!({"goal":goal}),
                json!({"type":"thread_goal_updated","goal":goal,"turnId":"t1"}),
            ),
            (
                "turn/diff/updated",
                json!({"diff":diff}),
                json!({"type":"turn_diff","unified_diff":diff}),
            ),
            (
                "hook/completed",
                json!({"run":run}),
                json!({"type":"hook_completed","run":{"id":"h1","event_name":"stop","status":"completed","duration_ms":120,"status_message":"Checks passed"}}),
            ),
            (
                "item/autoApprovalReview/completed",
                json!({"reviewId":"r1","review":{"status":"approved","rationale":"Read-only command"}}),
                json!({"type":"guardian_assessment","id":"r1","status":"approved","rationale":"Read-only command","turn_id":"t1"}),
            ),
            (
                "item/commandExecution/terminalInteraction",
                json!({"itemId":"c1","stdin":"private input"}),
                json!({"type":"terminal_interaction","call_id":"c1","stdin":"private input"}),
            ),
        ];
        let count = records.len();
        for ((method, mut params, record), expected) in records.into_iter().zip(&fixture) {
            params["turnId"] = json!("t1");
            session.on_notification(method, params);
            let draft = parser
                .feed(&json!({"type":"event_msg","payload":record}))
                .pop()
                .unwrap();
            let live = log.lock().get(&expected.id).unwrap().clone();
            assert_eq!(draft.id, expected.id);
            assert_eq!(draft.data, expected.data);
            assert_eq!(live.data, expected.data);
            assert_eq!(live.parent_id, expected.parent_id);
            assert_eq!(live.turn_id, expected.turn_id);
            assert_eq!(draft.turn_id, expected.turn_id);
        }
        assert_eq!(log.lock().len(), count);
        for (method, record, expected) in [
            (
                "modelProvider/authRecoveryStarted",
                "auth_recovery_started",
                "running",
            ),
            (
                "modelProvider/authRecoveryCompleted",
                "auth_recovery_completed",
                "completed",
            ),
        ] {
            let mut p = json!({"turnId":"t1","provider":"local","message":"Refreshing sk-abcdefghijklmnopqrstuvwxyz"});
            session.on_notification(method, p.clone());
            p["type"] = json!(record);
            let saved = parser
                .feed(&json!({"type":"event_msg","payload":p}))
                .pop()
                .unwrap();
            let live = log.lock().get("cx-auth-recovery-t1").unwrap().clone();
            assert_eq!(saved.data, live.data);
            assert_eq!(live.data["status"], expected);
            assert!(!live.data["text"].as_str().unwrap().contains("sk-"));
        }
        session.on_subagent_notification(
            "child",
            "thread/realtime/error",
            json!({"message":"Audio stopped"}),
        );
        assert!(log.lock().iter().any(|e| e.kind == "error"
            && e.data["message"] == "Audio stopped"
            && e.parent_id.as_deref() == Some("cx-sa-child")));
        session.on_subagent_notification(
            "child",
            "thread/goal/updated",
            json!({"goal":{"objective":"child","status":"active"}}),
        );
        assert_eq!(
            log.lock()
                .get("goal:current@child")
                .unwrap()
                .parent_id
                .as_deref(),
            Some("cx-sa-child")
        );
        assert_eq!(
            log.lock().get(GOAL_ID).unwrap().data["goal"]["objective"],
            "Ship the fix"
        );
        let clear = json!({"type":"message","role":"user","content":[{"type":"input_text","text":"<codex_internal_context source=\"user_goal\">\nUser cleared the goal.\n</codex_internal_context>"}]});
        assert!(parser
            .feed(&json!({"type":"response_item","payload":clear}))
            .is_empty());
        let mut clear = clear;
        clear["internal_chat_message_metadata_passthrough"] =
            json!({"content_item_kinds":["user.goal"]});
        let saved = parser
            .feed(&json!({"type":"response_item","payload":clear}))
            .pop()
            .unwrap();
        session.on_notification("thread/goal/cleared", json!({}));
        assert!(saved.data["goal"].is_null());
        assert_eq!(log.lock().get(GOAL_ID).unwrap().data, saved.data);
    }
}

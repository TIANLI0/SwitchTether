use serde_json::{json, Value};

use super::mapper::*;
use crate::agents::store::SessionLog;

pub(crate) fn fixture(name: &str) -> Vec<Value> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/opencode")
        .join(name);
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// Replays recorded `opencode serve` events of one session through the mapper.
pub(crate) fn replay(events: &[Value], session: Option<&str>) -> SessionLog {
    let mut log = SessionLog::new("opencode:test", None);
    let mut m = OcMapper::new(Some("D:\\develop\\_work\\oc-research\\scratch".into()));
    let first = events
        .iter()
        .find_map(|e| e.pointer("/properties/info/id").and_then(Value::as_str))
        .map(String::from);
    let sid = session.map(String::from).or(first).unwrap();
    for e in events {
        let p = &e["properties"];
        match e["type"].as_str().unwrap_or_default() {
            "message.updated" if p["info"]["sessionID"] == json!(sid) => {
                m.message(&p["info"], &mut log, false)
            }
            "message.part.updated" if p["part"]["sessionID"] == json!(sid) => {
                m.part(&p["part"], &mut log, false)
            }
            "message.part.delta" if p["sessionID"] == json!(sid) => m.delta(
                p["partID"].as_str().unwrap(),
                p["field"].as_str().unwrap(),
                p["delta"].as_str().unwrap(),
                &mut log,
                false,
            ),
            _ => {}
        }
    }
    log
}

fn kinds(log: &SessionLog) -> Vec<String> {
    log.iter().map(|e| e.kind.clone()).collect()
}

#[test]
fn replaying_an_image_part_counts_it_only_once() {
    let mut log = SessionLog::new("opencode:test", None);
    let mut mapper = OcMapper::new(None);
    mapper.message(&json!({"id":"m","role":"user"}), &mut log, false);
    for id in ["a", "a", "b"] {
        mapper.part(
            &json!({"id":id,"messageID":"m","type":"file","mime":"image/png"}),
            &mut log,
            true,
        );
    }
    assert_eq!(log.get("ocu:m").unwrap().data["images"], 2);
}

#[test]
fn recorded_turn_with_permission_question_and_abort() {
    let log = replay(&fixture("sse_permission_question_abort.jsonl"), None);
    let k = kinds(&log);
    // The prompt, the plan, a shell command, the question and the final answer, in order.
    let first_user = k.iter().position(|x| x == "user_message").unwrap();
    let plan = k.iter().position(|x| x == "plan").unwrap();
    assert!(first_user < plan);
    let users: Vec<_> = log.iter().filter(|e| e.kind == "user_message").collect();
    assert_eq!(users.len(), 2);
    assert!(users[0].data["text"]
        .as_str()
        .unwrap()
        .starts_with("First call the todowrite"));
    let bash = log
        .iter()
        .find(|e| e.kind == "tool_call" && e.data["name"] == "bash")
        .unwrap();
    assert_eq!(bash.data["category"], "shell");
    assert_eq!(bash.data["status"], "completed");
    assert_eq!(bash.data["exitCode"], 0);
    assert_eq!(bash.data["input"]["command"], "echo hello > a.txt");
    let res = log
        .get(&format!("res:{}", bash.data["callId"].as_str().unwrap()))
        .unwrap();
    assert_eq!(res.data["text"], "(no output)");
    // The question tool's recorded answer resolves its card.
    let q = log.iter().find(|e| e.kind == "question").unwrap();
    assert_eq!(q.data["resolved"], true);
    assert_eq!(
        q.data["questions"][0]["question"],
        "Which color do you prefer?"
    );
    assert_eq!(q.data["questions"][0]["options"][1]["label"], "Blue");
    assert_eq!(q.data["answers"]["q0"], "blue");
    // The final plan has both items done.
    let plans: Vec<_> = log.iter().filter(|e| e.kind == "plan").collect();
    assert_eq!(
        plans.last().unwrap().data["items"][1]["status"],
        "completed"
    );
    let answers: Vec<String> = log
        .iter()
        .filter(|e| e.kind == "assistant_message")
        .map(|e| e.data["text"].as_str().unwrap().to_string())
        .collect();
    assert!(answers.iter().any(|t| t == "DONE blue"));
    assert!(log
        .iter()
        .filter(|e| e.kind == "assistant_message")
        .all(|e| e.data["model"] == "opencode/deepseek-v4.1-flash-free"));
    // One usage row for the first turn (sum of its four steps).
    let usage: Vec<_> = log.iter().filter(|e| e.kind == "usage").collect();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].data["inputTokens"], 10029 + 211 + 138 + 134 + 161);
    // The second turn was stopped: its reasoning ends, an interrupted marker follows.
    let last = log.iter().last().unwrap();
    assert_eq!(last.kind, "status");
    assert_eq!(last.data["state"], "interrupted");
    let thought = log.iter().find(|e| e.kind == "reasoning").unwrap();
    assert!(!thought.streaming);
    assert!(thought.data["text"]
        .as_str()
        .unwrap()
        .starts_with("The user wants"));
    assert!(log.iter().all(|e| e.kind != "error"));
}

#[test]
fn recorded_write_edit_and_subagent() {
    let events = fixture("sse_write_edit_task.jsonl");
    let log = replay(&events, None);
    let changes: Vec<_> = log.iter().filter(|e| e.kind == "file_change").collect();
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].data["path"], "notes.txt");
    assert_eq!(changes[0].data["change"], "add");
    assert!(changes[0].data["diff"].as_str().unwrap().contains("+alpha"));
    assert_eq!(changes[1].data["change"], "modify");
    assert!(changes[1].data["diff"].as_str().unwrap().contains("-alpha"));
    assert_eq!(changes[1].data["additions"], 1);
    assert_eq!(changes[1].data["deletions"], 1);
    let write = log
        .iter()
        .find(|e| e.kind == "tool_call" && e.data["name"] == "write")
        .unwrap();
    assert_eq!(write.data["title"], "notes.txt");
    assert_eq!(write.data["category"], "write");
    assert!(write.data["input"]["file_path"]
        .as_str()
        .unwrap()
        .ends_with("notes.txt"));
    let sa = log.iter().find(|e| e.kind == "subagent").unwrap();
    assert_eq!(sa.data["agentId"], "ses_dcdc7c57dffeu9mGDyaitxOR6k");
    assert_eq!(sa.data["agentType"], "explore");
    assert_eq!(sa.data["status"], "completed");
    assert!(sa.data["result"].as_str().unwrap().contains("Total files"));
    assert!(!sa.data["result"].as_str().unwrap().contains("<task"));
    // The child session's own events are not part of the parent's timeline.
    assert!(log
        .iter()
        .all(|e| !(e.kind == "tool_call" && e.data["name"] == "bash")));
    // …but replaying the child session gives its steps.
    let child = replay(&events, Some("ses_dcdc7c57dffeu9mGDyaitxOR6k"));
    assert!(child
        .iter()
        .any(|e| e.kind == "tool_call" && e.data["name"] == "bash"));
}

#[test]
fn database_rows_give_the_same_timeline_as_live_events() {
    // Rebuild what the database holds (latest version of every message / part) from the
    // recorded events, then replay it as rows.
    let events = fixture("sse_write_edit_task.jsonl");
    let sid = "ses_dcdc7facfffeds0Bc0YyFxKjvq";
    let mut msgs: Vec<(String, Value)> = Vec::new();
    let mut parts: Vec<(String, String, Value)> = Vec::new();
    for e in &events {
        let p = &e["properties"];
        match e["type"].as_str().unwrap() {
            "message.updated" if p["info"]["sessionID"] == json!(sid) => {
                let id = p["info"]["id"].as_str().unwrap().to_string();
                msgs.retain(|m| m.0 != id);
                msgs.push((id, p["info"].clone()));
            }
            "message.part.updated" if p["part"]["sessionID"] == json!(sid) => {
                let id = p["part"]["id"].as_str().unwrap().to_string();
                parts.retain(|x| x.0 != id);
                parts.push((
                    id,
                    p["part"]["messageID"].as_str().unwrap().to_string(),
                    p["part"].clone(),
                ));
            }
            _ => {}
        }
    }
    msgs.sort_by(|a, b| a.0.cmp(&b.0));
    let mut log = SessionLog::new("opencode:test", None);
    let mut m = OcMapper::new(Some("D:\\develop\\_work\\oc-research\\scratch".into()));
    feed_rows(&mut m, &msgs, &parts, &mut log, false);
    let live = replay(&events, None);
    let ids = |l: &SessionLog| {
        let mut v: Vec<String> = l.iter().map(|e| e.id.clone()).collect();
        v.sort();
        v
    };
    assert_eq!(ids(&log), ids(&live));
    // Rows come in conversation order: the prompt first, the answer last.
    assert_eq!(log.iter().next().unwrap().kind, "user_message");
    assert!(log
        .iter()
        .filter(|e| e.kind == "assistant_message")
        .last()
        .unwrap()
        .data["text"]
        .as_str()
        .unwrap()
        .contains("FINISHED"));
    assert!(log.iter().all(|e| !e.streaming));
}

#[test]
fn answers_go_back_in_question_order() {
    let q = question_data(
        &json!({"questions": [
            {"question": "Color?", "header": "Color", "options": [{"label": "Red", "description": ""}]},
            {"question": "Sizes?", "header": "Size", "multiple": true, "options": []}
        ]}),
        Some("que_1"),
    );
    assert_eq!(q["requestId"], "que_1");
    assert_eq!(q["questions"][1]["multiSelect"], true);
    let a = answers_for_opencode(&q, &json!({"q0": "Red", "q1": ["S", "M"]}));
    assert_eq!(
        a,
        vec![vec!["Red".to_string()], vec!["S".into(), "M".into()]]
    );
    let none = answers_for_opencode(&q, &json!({}));
    assert_eq!(none, vec![Vec::<String>::new(), Vec::new()]);
    let back = answers_map(&q, &[json!(["Red"]), json!(["S", "M"])]);
    assert_eq!(back, json!({"q0": "Red", "q1": ["S", "M"]}));
}

#[test]
fn hidden_command_prompt_and_phone_source() {
    let mut log = SessionLog::new("opencode:test", None);
    let mut m = OcMapper::new(None);
    m.expect_phone_message("hello   there");
    m.message(
        &json!({"id": "msg_1", "role": "user", "time": {"created": 1}}),
        &mut log,
        false,
    );
    m.part(
        &json!({"id": "prt_1", "messageID": "msg_1", "type": "text", "text": "hello there"}),
        &mut log,
        false,
    );
    assert_eq!(log.get("ocu:msg_1").unwrap().data["source"], "phone");
    m.hide_next_user_message();
    m.message(
        &json!({"id": "msg_2", "role": "user", "time": {"created": 2}}),
        &mut log,
        false,
    );
    m.part(
        &json!({"id": "prt_2", "messageID": "msg_2", "type": "text", "text": "Expanded template"}),
        &mut log,
        false,
    );
    assert!(log.get("ocu:msg_2").is_none());
    // Synthetic text (context OpenCode adds) is not part of the user's message.
    m.message(
        &json!({"id": "msg_3", "role": "user", "time": {"created": 3}}),
        &mut log,
        false,
    );
    m.part(
        &json!({"id": "prt_3", "messageID": "msg_3", "type": "text", "text": "typed"}),
        &mut log,
        false,
    );
    m.part(
        &json!({"id": "prt_4", "messageID": "msg_3", "type": "text", "text": "file dump", "synthetic": true}),
        &mut log,
        false,
    );
    assert_eq!(log.get("ocu:msg_3").unwrap().data["text"], "typed");
    assert_eq!(log.get("ocu:msg_3").unwrap().data["source"], "unknown");
}

//! The hub with an OpenCode database in a sandbox: history, sub-agents, live observation and
//! tailing, read-only tools. Rows are the recorded real session (`sse_write_edit_task.jsonl`)
//! stored the way OpenCode stores them (JSON without the ids).

use std::sync::Arc;

use rusqlite::Connection;
use serde_json::{json, Value};

use super::mapper_tests::fixture;
use crate::agents::claude::ClaudeObserver;
use crate::agents::model::Liveness;
use crate::agents::{AgentHub, SessionQuery};
use crate::backend::UnavailableBackend;
use crate::events::EventBus;

const PARENT: &str = "ses_dcdc7facfffeds0Bc0YyFxKjvq";
const CHILD: &str = "ses_dcdc7c57dffeu9mGDyaitxOR6k";

fn strip_ids(v: &Value) -> String {
    let mut v = v.clone();
    if let Some(o) = v.as_object_mut() {
        o.remove("id");
        o.remove("sessionID");
        o.remove("messageID");
    }
    v.to_string()
}

/// Writes the recorded session into a database with OpenCode's tables; `t0` shifts all times.
fn build_db(path: &std::path::Path, cwd: &str, t0: i64) -> Connection {
    let c = Connection::open(path).unwrap();
    c.execute_batch(
        "CREATE TABLE session (id TEXT PRIMARY KEY, project_id TEXT NOT NULL, parent_id TEXT, slug TEXT NOT NULL,
            directory TEXT NOT NULL, title TEXT NOT NULL, version TEXT NOT NULL, time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL, time_archived INTEGER);
         CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL, data TEXT NOT NULL);
         CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT NOT NULL, session_id TEXT NOT NULL,
            time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL);
         CREATE TABLE todo (session_id TEXT NOT NULL, content TEXT NOT NULL, status TEXT NOT NULL,
            priority TEXT NOT NULL, position INTEGER NOT NULL, time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL);",
    )
    .unwrap();
    c.execute(
        "INSERT INTO session VALUES (?1, 'global', NULL, 'lucky', ?2, 'Write notes and count files', '1.19.6', ?3, ?3, NULL)",
        rusqlite::params![PARENT, cwd, t0],
    )
    .unwrap();
    c.execute(
        "INSERT INTO session VALUES (?1, 'global', ?2, 'stellar', ?3, 'Count files in directory (@explore subagent)', '1.19.6', ?4, ?4, NULL)",
        rusqlite::params![CHILD, PARENT, cwd, t0],
    )
    .unwrap();
    for e in fixture("sse_write_edit_task.jsonl") {
        let p = &e["properties"];
        match e["type"].as_str().unwrap() {
            "message.updated" => {
                let i = &p["info"];
                c.execute(
                    "INSERT OR REPLACE INTO message VALUES (?1, ?2, ?3, ?3, ?4)",
                    rusqlite::params![
                        i["id"].as_str().unwrap(),
                        i["sessionID"].as_str().unwrap(),
                        t0,
                        strip_ids(i)
                    ],
                )
                .unwrap();
            }
            "message.part.updated" => {
                let x = &p["part"];
                c.execute(
                    "INSERT OR REPLACE INTO part VALUES (?1, ?2, ?3, ?4, ?4, ?5)",
                    rusqlite::params![
                        x["id"].as_str().unwrap(),
                        x["messageID"].as_str().unwrap(),
                        x["sessionID"].as_str().unwrap(),
                        t0,
                        strip_ids(x)
                    ],
                )
                .unwrap();
            }
            _ => {}
        }
    }
    c.execute(
        "INSERT INTO todo VALUES (?1, 'Write notes.txt', 'completed', 'high', 0, ?2, ?2)",
        rusqlite::params![PARENT, t0],
    )
    .unwrap();
    c
}

fn hub(tmp: &std::path::Path) -> Arc<AgentHub> {
    let bus = EventBus::new(256);
    let hub = AgentHub::new(
        bus,
        Arc::new(UnavailableBackend),
        ClaudeObserver::new(tmp.join("claude"), None),
    );
    hub.set_opencode_db(tmp.join("opencode.db"));
    hub
}

#[tokio::test]
async fn opencode_history_subagents_and_read_only_tools() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().to_string_lossy().replace('\\', "/");
    let old = crate::util::now_ms() - 3_600_000;
    let _c = build_db(&tmp.path().join("opencode.db"), &cwd, old);
    let hub = hub(tmp.path());
    let id = format!("opencode:{PARENT}");

    let (items, _) = hub
        .list(&SessionQuery {
            agent: Some("opencode".into()),
            ..Default::default()
        })
        .await;
    // The sub-agent session is listed under its parent only.
    assert_eq!(items.len(), 1, "{items:?}");
    let s = &items[0];
    assert_eq!(s.id, id);
    assert_eq!(s.liveness, Liveness::Ended);
    assert_eq!(s.title.as_deref(), Some("Write notes and count files"));
    assert!(s.source_path.as_deref().unwrap().starts_with("sqlite:"));

    let d = hub.detail(&id).await.unwrap();
    assert_eq!(d["capabilities"]["readHistory"], "VERIFIED");
    assert_eq!(d["claudeReadTools"], true);
    assert_eq!(d["sessionTools"], json!(["task_output", "plan", "export"]));
    // No `opencode` binary in the sandbox: nothing can resume it here.
    assert_eq!(d["resumable"], false);

    let ev = hub.events(&id, None, None, 500).await.unwrap();
    let events = ev["events"].as_array().unwrap();
    let kinds: Vec<&str> = events.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds[0], "user_message");
    assert_eq!(kinds.iter().filter(|k| **k == "file_change").count(), 2);
    assert!(kinds.contains(&"subagent"));

    let tree = hub.subagent_tree(&id).await.unwrap();
    let agents = tree["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0]["agentId"], CHILD);
    assert_eq!(agents[0]["agentType"], "explore");
    assert_eq!(tree["stoppable"], false);

    let sub = hub
        .subagent_events(&id, CHILD, None, None, 200)
        .await
        .unwrap();
    assert!(sub["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["kind"] == "tool_call" && e["data"]["name"] == "bash"));
    assert_eq!(sub["meta"]["agentType"], "explore");
    assert_eq!(sub["meta"]["finished"], true);
    assert!(hub
        .subagent_events(&id, "ses_unknown", None, None, 10)
        .await
        .is_err());

    let plan = hub.claude_tool(&id, "plan", &json!({})).await.unwrap();
    assert_eq!(plan["exists"], true);
    assert!(plan["content"]
        .as_str()
        .unwrap()
        .contains("[x] Write notes.txt"));
    let export = hub.claude_tool(&id, "export", &json!({})).await.unwrap();
    assert!(export["text"].as_str().unwrap().contains("FINISHED"));
    let call = events
        .iter()
        .find(|e| e["kind"] == "tool_call" && e["data"]["name"] == "write")
        .unwrap()["data"]["callId"]
        .as_str()
        .unwrap()
        .to_string();
    let out = hub
        .claude_tool(&id, "task_output", &json!({ "taskId": call }))
        .await
        .unwrap();
    assert_eq!(out["output"], "Wrote file successfully.");
    // Everything that would need the process is refused (observe-only).
    assert!(hub
        .claude_tool(&id, "rename", &json!({ "title": "x" }))
        .await
        .is_err());
    assert!(hub.send_message(&id, "hi", None).await.is_err());
}

#[tokio::test]
async fn opencode_session_written_now_is_observed_live_and_tailed() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().to_string_lossy().replace('\\', "/");
    let now = crate::util::now_ms();
    let c = build_db(&tmp.path().join("opencode.db"), &cwd, now - 5_000);
    let hub = hub(tmp.path());
    let id = format!("opencode:{PARENT}");
    // Finished a few seconds ago: idle, observed.
    let s = hub.summary(&id).await.unwrap();
    assert_eq!(s.liveness, Liveness::Live);
    assert_eq!(s.status, "idle");
    assert_eq!(s.control, crate::agents::model::Control::Observe);
    assert_eq!(
        s.model.as_deref(),
        Some("opencode/deepseek-v4.1-flash-free")
    );
    let before = hub.events(&id, None, None, 500).await.unwrap()["events"]
        .as_array()
        .unwrap()
        .len();

    // A new turn starts on the computer: a user message, an open assistant message, a text part.
    c.execute(
        "INSERT INTO message VALUES ('msg_zz1', ?1, ?2, ?2, ?3)",
        rusqlite::params![PARENT, now, json!({"role": "user", "time": {"created": now}, "agent": "build", "model": {"providerID": "opencode", "modelID": "big-pickle"}}).to_string()],
    )
    .unwrap();
    c.execute(
        "INSERT INTO part VALUES ('prt_zz1', 'msg_zz1', ?1, ?2, ?2, ?3)",
        rusqlite::params![
            PARENT,
            now,
            json!({"type": "text", "text": "And one more thing"}).to_string()
        ],
    )
    .unwrap();
    c.execute(
        "INSERT INTO message VALUES ('msg_zz2', ?1, ?2, ?2, ?3)",
        rusqlite::params![PARENT, now + 1, json!({"role": "assistant", "parentID": "msg_zz1", "time": {"created": now}, "providerID": "opencode", "modelID": "big-pickle"}).to_string()],
    )
    .unwrap();
    c.execute(
        "INSERT INTO part VALUES ('prt_zz2', 'msg_zz2', ?1, ?2, ?2, ?3)",
        rusqlite::params![
            PARENT,
            now + 1,
            json!({"type": "text", "text": "Working on it", "time": {"start": now}}).to_string()
        ],
    )
    .unwrap();
    c.execute(
        "UPDATE session SET time_updated = ?2 WHERE id = ?1",
        rusqlite::params![PARENT, now + 1],
    )
    .unwrap();
    let s = hub.summary(&id).await.unwrap();
    assert_eq!(s.status, "busy");
    hub.tail_once();
    let ev = hub.events(&id, None, None, 500).await.unwrap();
    let events = ev["events"].as_array().unwrap();
    assert_eq!(events.len(), before + 2);
    let last = events.last().unwrap();
    assert_eq!(last["kind"], "assistant_message");
    assert_eq!(last["streaming"], true);
    assert_eq!(last["data"]["model"], "opencode/big-pickle");
    let user = &events[events.len() - 2];
    assert_eq!(user["data"]["text"], "And one more thing");
    // The part grows: the same event is updated in place.
    c.execute(
        "UPDATE part SET data = ?2, time_updated = ?3 WHERE id = ?1",
        rusqlite::params!["prt_zz2", json!({"type": "text", "text": "Working on it. Done.", "time": {"start": now, "end": now + 2}}).to_string(), now + 2],
    )
    .unwrap();
    hub.tail_once();
    let ev = hub.events(&id, None, None, 500).await.unwrap();
    let events = ev["events"].as_array().unwrap();
    assert_eq!(events.len(), before + 2);
    assert_eq!(
        events.last().unwrap()["data"]["text"],
        "Working on it. Done."
    );
    assert_eq!(events.last().unwrap()["streaming"], false);
}

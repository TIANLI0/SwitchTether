//! `ManagedOpenCode` against a fake `opencode serve` (HTTP + server-sent events): what is sent,
//! and how the server's events become the session's state and timeline.

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::response::sse::{Event, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::sync::broadcast;

use super::http::OcClient;
use super::managed::{ManagedOpenCode, ManagedOpenCodeOptions};
use crate::agents::managed::ManagedSession;
use crate::agents::store::SessionLog;

const SID: &str = "ses_test";

#[derive(Clone)]
struct Fake {
    tx: broadcast::Sender<Value>,
    calls: Arc<Mutex<Vec<(String, Value)>>>,
}

impl Fake {
    fn emit(&self, kind: &str, props: Value) {
        let _ = self.tx.send(json!({ "type": kind, "properties": props }));
    }
    fn record(&self, what: String, body: Value) {
        self.calls.lock().push((what, body));
    }
}

async fn events(
    State(f): State<Fake>,
) -> Sse<impl futures::Stream<Item = Result<Event, Infallible>>> {
    let rx = f.tx.subscribe();
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(v) => return Some((Ok(Event::default().data(v.to_string())), rx)),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => return None,
            }
        }
    });
    Sse::new(stream)
}

async fn fake_server() -> (Fake, u16) {
    let (tx, _) = broadcast::channel(256);
    let fake = Fake {
        tx,
        calls: Arc::new(Mutex::new(Vec::new())),
    };
    let app = Router::new()
        .route("/event", get(events))
        .route(
            "/session",
            post(|State(f): State<Fake>, Json(b): Json<Value>| async move {
                f.record("create".into(), b);
                Json(json!({ "id": SID, "title": "New session - 2026-12-01T00:00:00.000Z", "time": {"created": 1} }))
            }),
        )
        .route(
            "/session/:id/prompt_async",
            post(|State(f): State<Fake>, Path(id): Path<String>, Json(b): Json<Value>| async move {
                f.record(format!("prompt {id}"), b.clone());
                let text = b["parts"][0]["text"].as_str().unwrap_or_default().to_string();
                f.emit("message.updated", json!({"sessionID": SID, "info": {"id": "msg_1", "sessionID": SID, "role": "user", "time": {"created": 1}}}));
                f.emit("message.part.updated", json!({"part": {"id": "prt_1", "sessionID": SID, "messageID": "msg_1", "type": "text", "text": text}}));
                f.emit("session.status", json!({"sessionID": SID, "status": {"type": "busy"}}));
                f.emit("message.updated", json!({"sessionID": SID, "info": {"id": "msg_2", "sessionID": SID, "role": "assistant", "parentID": "msg_1", "providerID": "p", "modelID": "m", "time": {"created": 2}}}));
                f.emit("message.part.updated", json!({"part": {"id": "prt_2", "sessionID": SID, "messageID": "msg_2", "type": "tool", "tool": "bash", "callID": "call_1", "state": {"status": "running", "input": {"command": "rm x"}, "time": {"start": 2}}}}));
                f.emit("permission.asked", json!({"id": "per_1", "sessionID": SID, "permission": "bash", "patterns": ["rm x"], "metadata": {"command": "rm x"}, "always": ["rm *"], "tool": {"messageID": "msg_2", "callID": "call_1"}}));
                Json(Value::Null)
            }),
        )
        .route(
            "/permission/:id/reply",
            post(|State(f): State<Fake>, Path(id): Path<String>, Json(b): Json<Value>| async move {
                f.record(format!("reply {id}"), b);
                Json(json!(true))
            }),
        )
        .route(
            "/question/:id/reply",
            post(|State(f): State<Fake>, Path(id): Path<String>, Json(b): Json<Value>| async move {
                f.record(format!("answer {id}"), b);
                Json(json!(true))
            }),
        )
        .route(
            "/question/:id/reject",
            post(|State(f): State<Fake>, Path(id): Path<String>| async move {
                f.record(format!("reject {id}"), Value::Null);
                Json(json!(true))
            }),
        )
        .route(
            "/session/:id/abort",
            post(|State(f): State<Fake>, Path(id): Path<String>| async move {
                f.record(format!("abort {id}"), Value::Null);
                f.emit("session.error", json!({"sessionID": id, "error": {"name": "MessageAbortedError", "data": {"message": "Aborted"}}}));
                f.emit("session.status", json!({"sessionID": id, "status": {"type": "idle"}}));
                Json(json!(true))
            }),
        )
        .route(
            "/session/:id/command",
            post(|State(f): State<Fake>, Path(id): Path<String>, Json(b): Json<Value>| async move {
                f.record(format!("command {id}"), b);
                Json(json!({}))
            }),
        )
        .route(
            "/config/providers",
            get(|| async {
                Json(json!({"providers": [{"id": "p", "name": "P", "models": {"m": {"name": "M", "limit": {"context": 1000}, "variants": {"high": {}}}}}], "default": {"p": "m"}}))
            }),
        )
        .route(
            "/command",
            get(|| async {
                Json(json!([{"name": "review", "description": "review changes", "hints": ["$ARGUMENTS"]}]))
            }),
        )
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (fake, port)
}

fn options(mode: Option<&str>) -> ManagedOpenCodeOptions {
    ManagedOpenCodeOptions {
        bin: "opencode".into(),
        cwd: std::env::temp_dir(),
        resume_session: None,
        fork: false,
        model: Some("p/m".into()),
        effort: Some("high".into()),
        permission_mode: mode.map(String::from),
        attachments_dir: None,
    }
}

async fn until(what: &str, f: impl Fn() -> bool) {
    for _ in 0..200 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {what}");
}

async fn start(mode: Option<&str>) -> (Fake, Arc<ManagedOpenCode>, Arc<Mutex<SessionLog>>) {
    let (fake, port) = fake_server().await;
    let log = Arc::new(Mutex::new(SessionLog::new("opencode:test", None)));
    let client = OcClient::new(port, "opencode", "pw", None);
    let m = ManagedOpenCode::attach(client, &options(mode), log.clone(), "managed")
        .await
        .unwrap();
    (fake, m, log)
}

#[tokio::test]
async fn prompt_permission_first_answer_wins_and_interrupt() {
    let (fake, m, log) = start(None).await;
    assert_eq!(m.native_session_id().as_deref(), Some(SID));
    assert_eq!(m.status(), "idle");
    m.send_message("delete x").await.unwrap();
    let prompt = fake
        .calls
        .lock()
        .iter()
        .find(|c| c.0.starts_with("prompt"))
        .cloned()
        .unwrap();
    assert_eq!(
        prompt.1["model"],
        json!({"providerID": "p", "modelID": "m"})
    );
    assert_eq!(prompt.1["variant"], "high");
    assert_eq!(prompt.1["agent"], "build");
    until("approval", || m.has_pending_requests()).await;
    assert_eq!(m.status(), "waiting");
    let ap = log.lock().get("ap:per_1").unwrap().data.clone();
    assert_eq!(ap["kind"], "command");
    assert_eq!(ap["command"], "rm x");
    assert_eq!(ap["title"], "rm x");
    assert_eq!(ap["resolved"], false);
    assert_eq!(log.lock().get("ocu:msg_1").unwrap().data["source"], "phone");

    m.respond("per_1", "allow_session", None, None, None, "phone")
        .await
        .unwrap();
    let reply = fake
        .calls
        .lock()
        .iter()
        .find(|c| c.0 == "reply per_1")
        .cloned()
        .unwrap();
    assert_eq!(reply.1, json!({"reply": "always"}));
    let again = m
        .respond("per_1", "deny", None, None, None, "other")
        .await
        .unwrap_err();
    assert_eq!(again.details.unwrap()["resolvedBy"], "phone");
    assert_eq!(m.status(), "busy");

    m.interrupt().await.unwrap();
    until("interrupted", || {
        log.lock()
            .get(super::STATUS_ID)
            .is_some_and(|e| e.data["state"] == "interrupted")
    })
    .await;
    assert_eq!(m.status(), "idle");
    // An abort is not an error row.
    assert!(log.lock().iter().all(|e| e.kind != "error"));
    m.kill();
    assert_eq!(m.status(), "completed");
}

#[tokio::test]
async fn answered_elsewhere_questions_modes_and_commands() {
    let (fake, m, log) = start(Some("acceptEdits")).await;
    // Edits are approved without asking in acceptEdits; the rest still asks.
    fake.emit("permission.asked", json!({"id": "per_e", "sessionID": SID, "permission": "edit", "patterns": ["a.txt"], "metadata": {}, "always": []}));
    until("auto approval", || {
        fake.calls.lock().iter().any(|c| c.0 == "reply per_e")
    })
    .await;
    assert!(log.lock().get("ap:per_e").is_none());
    fake.emit("permission.asked", json!({"id": "per_b", "sessionID": SID, "permission": "bash", "patterns": ["ls"], "metadata": {}, "always": []}));
    until("approval", || m.has_pending_requests()).await;
    // Answered in the user's own OpenCode window.
    fake.emit(
        "permission.replied",
        json!({"sessionID": SID, "requestID": "per_b", "reply": "reject"}),
    );
    until("resolved elsewhere", || !m.has_pending_requests()).await;
    let ap = log.lock().get("ap:per_b").unwrap().data.clone();
    assert_eq!(ap["decision"], "deny");
    assert_eq!(ap["by"], "desktop");
    // Another session's request is not ours.
    fake.emit("permission.asked", json!({"id": "per_x", "sessionID": "ses_other", "permission": "bash", "patterns": ["ls"], "metadata": {}, "always": []}));

    // A question, answered from the phone.
    fake.emit("question.asked", json!({"id": "que_1", "sessionID": SID, "questions": [{"question": "Color?", "header": "Color", "options": [{"label": "Red", "description": ""}, {"label": "Blue", "description": ""}]}], "tool": {"messageID": "msg_9", "callID": "call_q"}}));
    until("question", || m.has_pending_requests()).await;
    let q = log.lock().get("q:call_q").unwrap().data.clone();
    assert_eq!(q["requestId"], "que_1");
    assert_eq!(q["questions"][0]["options"][1]["label"], "Blue");
    m.respond(
        "que_1",
        "answer",
        None,
        None,
        Some(json!({"q0": "Blue"})),
        "phone",
    )
    .await
    .unwrap();
    let ans = fake
        .calls
        .lock()
        .iter()
        .find(|c| c.0 == "answer que_1")
        .cloned()
        .unwrap();
    assert_eq!(ans.1, json!({"answers": [["Blue"]]}));
    assert_eq!(
        log.lock().get("q:call_q").unwrap().data["answers"]["q0"],
        "Blue"
    );
    assert!(log.lock().get("ap:per_x").is_none());

    // Plan mode runs OpenCode's plan agent; a server command goes to `/command`.
    m.set_permission_mode("plan").await.unwrap();
    assert_eq!(m.permission_mode().as_deref(), Some("plan"));
    m.send_message("/review branch main").await.unwrap();
    until("command", || {
        fake.calls.lock().iter().any(|c| c.0.starts_with("command"))
    })
    .await;
    let cmd = fake
        .calls
        .lock()
        .iter()
        .find(|c| c.0.starts_with("command"))
        .cloned()
        .unwrap();
    assert_eq!(cmd.1["command"], "review");
    assert_eq!(cmd.1["arguments"], "branch main");
    assert_eq!(cmd.1["agent"], "plan");
    assert_eq!(cmd.1["model"], "p/m");
    // The typed command is the user's bubble.
    assert!(log
        .lock()
        .iter()
        .any(|e| e.kind == "user_message" && e.data["text"] == "/review branch main"));
    // An unknown "/…" is an ordinary message.
    m.send_message("/notacommand hi").await.unwrap();
    assert!(fake
        .calls
        .lock()
        .iter()
        .any(|c| c.0.starts_with("prompt") && c.1["parts"][0]["text"] == "/notacommand hi"));

    // Models of the server, with the model's variants as efforts; context use.
    let models = m.models().await;
    assert_eq!(models["models"][0]["value"], "p/m");
    assert!(m.set_model(Some("no-provider")).await.is_err());
    let tools = m.session_tool("commands", &json!({})).await.unwrap();
    assert!(tools
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["name"] == "review"));
    m.kill();
}

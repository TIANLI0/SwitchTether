//! Live smoke test of SwitchTether-managed OpenCode sessions (SwitchTether's own `opencode
//! serve`). Spends a few model turns of the signed-in OpenCode; run manually, never in CI:
//!
//!   cargo run -p switchtether-core --example opencode_smoke -- [provider/model] [variant]
//!
//! Through the hub, exactly as the phone's requests do, in a scratch directory:
//! 1. new session with a one-word prompt; detail, models, session tools;
//! 2. options changed while it runs (model / variant, permission mode, rename);
//! 3. a permission request (a file outside the project) approved from the "phone", a second
//!    answer refused with 409;
//! 4. OpenCode's question tool answered from the "phone";
//! 5. a slash command (`/compact`);
//! 6. a long answer interrupted;
//! 7. the server stopped, then a message continues the same session in a new server and must
//!    remember the first answer;
//! 8. a fork of the conversation.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use switchtether_core::agents::claude::ClaudeObserver;
use switchtether_core::agents::{AgentHub, CreateSession};
use switchtether_core::backend::UnavailableBackend;
use switchtether_core::events::EventBus;

type Rx = tokio::sync::broadcast::Receiver<Arc<switchtether_core::events::EventFrame>>;

#[derive(Default)]
struct Auto {
    approve: bool,
    answer: Option<Value>,
}

async fn wait_state(
    rx: &mut Rx,
    hub: &AgentHub,
    want: &[&str],
    auto: &Auto,
    started: Instant,
) -> Vec<Value> {
    let mut seen = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(300);
    while Instant::now() < deadline {
        let ev = match tokio::time::timeout(Duration::from_secs(120), rx.recv()).await {
            Ok(Ok(ev)) => ev,
            Ok(Err(_)) => continue,
            Err(_) => {
                println!("(no events for 120s)");
                break;
            }
        };
        if ev.topic != "session.event" {
            continue;
        }
        let d = ev.data.clone();
        let kind = d["kind"].as_str().unwrap_or("").to_string();
        if d["streaming"] != Value::Bool(true) {
            let text = match kind.as_str() {
                "assistant_message" | "user_message" | "reasoning" | "system" => {
                    d["data"]["text"].as_str().unwrap_or("").to_string()
                }
                "tool_call" => format!(
                    "{} [{}] {}",
                    d["data"]["name"], d["data"]["status"], d["data"]["title"]
                ),
                "tool_result" => d["data"]["text"].as_str().unwrap_or("").to_string(),
                "approval_request" => format!(
                    "{} {} resolved={} decision={} by={}",
                    d["data"]["toolName"],
                    d["data"]["title"],
                    d["data"]["resolved"],
                    d["data"]["decision"],
                    d["data"]["by"]
                ),
                "question" => format!(
                    "{} resolved={} answers={}",
                    d["data"]["questions"][0]["question"],
                    d["data"]["resolved"],
                    d["data"]["answers"]
                ),
                "error" => d["data"]["message"].to_string(),
                _ => d["data"].to_string(),
            };
            let text: String = text.replace(['\n', '\r'], " ").chars().take(120).collect();
            println!(
                "[{:>5.1}s] {:<18} {}",
                started.elapsed().as_secs_f32(),
                kind,
                text
            );
        }
        let sid = d["sessionId"].as_str().unwrap_or_default().to_string();
        if auto.approve && kind == "approval_request" && d["data"]["resolved"] == false {
            let rid = d["data"]["requestId"].as_str().unwrap().to_string();
            let r = hub
                .respond(&sid, &rid, "allow", None, None, None, "phone")
                .await;
            println!(
                "  -> approve: {:?}",
                r.as_ref().map(|_| "ok").map_err(|e| e.to_string())
            );
            let again = hub
                .respond(&sid, &rid, "deny", None, None, None, "second-device")
                .await;
            println!(
                "  -> second answer: {}",
                again
                    .err()
                    .map(|e| format!("rejected {:?} {}", e.code, e.details.unwrap_or_default()))
                    .unwrap_or_else(|| "NOT REJECTED (bug)".into())
            );
        }
        if let (Some(ans), true) = (
            &auto.answer,
            kind == "question" && d["data"]["resolved"] == false,
        ) {
            let rid = d["data"]["requestId"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let r = hub
                .respond(&sid, &rid, "answer", None, None, Some(ans.clone()), "phone")
                .await;
            println!(
                "  -> answer {ans}: {:?}",
                r.as_ref().map(|_| "ok").map_err(|e| e.to_string())
            );
        }
        let state = d["data"]["state"].as_str().unwrap_or("").to_string();
        let rolling = d["id"] == "status:current";
        seen.push(d);
        if kind == "status" && rolling && want.contains(&state.as_str()) {
            break;
        }
    }
    seen
}

/// Waits for the first turn of a session that just started (its opening `idle` row is skipped).
async fn wait_state_after_start(
    rx: &mut Rx,
    hub: &AgentHub,
    want: &[&str],
    auto: &Auto,
    started: Instant,
) -> Vec<Value> {
    let mut all = Vec::new();
    loop {
        let ev = wait_state(rx, hub, &["running", "idle", "interrupted"], auto, started).await;
        let last = ev.last().map(|e| e["data"]["state"].clone());
        all.extend(ev);
        match last.as_ref().and_then(Value::as_str) {
            Some("running") => {
                all.extend(wait_state(rx, hub, want, auto, started).await);
                return all;
            }
            Some(_) if all.iter().any(|e| e["kind"] == "assistant_message") => return all,
            Some(_) => continue,
            None => return all,
        }
    }
}

fn texts(events: &[Value], kind: &str) -> Vec<String> {
    events
        .iter()
        .filter(|e| e["kind"] == kind && e["streaming"] != Value::Bool(true))
        .filter_map(|e| e["data"]["text"].as_str().map(str::to_string))
        .collect()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let model = args
        .first()
        .cloned()
        .unwrap_or_else(|| "opencode/deepseek-v4.1-flash-free".into());
    let effort = args.get(1).cloned();
    let bus = EventBus::new(10_000);
    let hub = AgentHub::new(
        bus.clone(),
        Arc::new(UnavailableBackend),
        ClaudeObserver::detect(),
    );
    println!("health: {}", hub.health().await);
    let dir = tempfile::tempdir()?;
    let cwd = std::fs::canonicalize(dir.path())?
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_string();
    let outside = tempfile::tempdir()?;
    let secret_file = outside.path().join("outside.txt");
    std::fs::write(&secret_file, "the outside word is TANGERINE\n")?;
    let mut rx = bus.subscribe();
    let started = Instant::now();
    let none = Auto::default();

    let catalog = hub.model_options("opencode", None).await;
    println!(
        "launcher models: {} entries (source {}), modes {}",
        catalog["models"].as_array().map_or(0, Vec::len),
        catalog["source"],
        catalog["permissionModes"].as_array().map_or(0, Vec::len)
    );

    // 1. New session.
    let s = match hub
        .create_managed(CreateSession {
            agent: "opencode".into(),
            cwd: cwd.clone(),
            prompt: Some("Reply with the single word PELICAN and nothing else.".into()),
            model: Some(model.clone()),
            permission_mode: None,
            resume_from: None,
            mode: None,
            effort: effort.clone(),
        })
        .await
    {
        Ok(s) => s,
        Err(e) => {
            println!("CREATE FAILED: {e}");
            return Ok(());
        }
    };
    println!(
        "1. created {} model={:?} effort={:?} managed={} origin={:?}",
        s.id, s.model, s.effort, s.managed, s.origin
    );
    let ev = wait_state_after_start(&mut rx, &hub, &["idle", "interrupted"], &none, started).await;
    println!("   answers: {:?}", texts(&ev, "assistant_message"));
    let d = hub.detail(&s.id).await?;
    println!(
        "   detail: status={} permissionMode={} sessionTools={} capabilities={}",
        d["status"], d["permissionMode"], d["sessionTools"], d["capabilities"]
    );
    let live = hub.model_options("opencode", Some(&s.id)).await;
    println!(
        "   live models: {} (first {})",
        live["models"].as_array().map_or(0, Vec::len),
        live["models"][0]
    );
    for tool in ["commands", "context_usage", "mcp_status", "plan"] {
        let r = hub.claude_tool(&s.id, tool, &json!({})).await;
        let shown = r.map(|v| {
            if tool == "commands" {
                json!(v["commands"]
                    .as_array()
                    .map(|a| a.iter().map(|c| c["name"].clone()).collect::<Vec<_>>()))
            } else {
                v
            }
        });
        println!(
            "   {tool}: {}",
            shown
                .map(|v| v.to_string())
                .unwrap_or_else(|e| e.to_string())
                .chars()
                .take(300)
                .collect::<String>()
        );
    }

    // 2. Options.
    let r = hub
        .set_session_options(
            &s.id,
            Some(model.clone()),
            effort.clone(),
            Some("acceptEdits".into()),
        )
        .await;
    println!(
        "2. options: {:?}",
        r.map(|x| (x.model, x.effort)).map_err(|e| e.to_string())
    );
    let r = hub
        .claude_tool(&s.id, "permission_mode", &json!({ "mode": "default" }))
        .await;
    println!(
        "   permission_mode default: {:?}",
        r.map_err(|e| e.to_string())
    );
    let r = hub
        .claude_tool(&s.id, "rename", &json!({ "title": "SwitchTether smoke" }))
        .await;
    println!("   rename: {:?}", r.map_err(|e| e.to_string()));

    // 3. Permission request (a file outside the project), approved from the phone.
    hub.send_message(
        &s.id,
        &format!(
            "Use the read tool to read the file {} and tell me the outside word.",
            secret_file.display()
        ),
        Some("cmd-approval"),
    )
    .await?;
    let ev = wait_state_after_start(
        &mut rx,
        &hub,
        &["idle", "interrupted"],
        &Auto {
            approve: true,
            answer: None,
        },
        started,
    )
    .await;
    println!(
        "3. answers: {:?} -> read outside file: {}",
        texts(&ev, "assistant_message"),
        texts(&ev, "assistant_message")
            .iter()
            .any(|a| a.to_uppercase().contains("TANGERINE"))
    );

    // 4. Question tool.
    hub.send_message(
        &s.id,
        "Use the question tool to ask me which color I prefer, with the options Red and Blue. Then reply with the word COLOR followed by my choice.",
        None,
    )
    .await?;
    let ev = wait_state_after_start(
        &mut rx,
        &hub,
        &["idle", "interrupted"],
        &Auto {
            approve: true,
            answer: Some(json!({ "q0": "Blue" })),
        },
        started,
    )
    .await;
    println!(
        "4. answers: {:?} -> got the answer: {}",
        texts(&ev, "assistant_message"),
        texts(&ev, "assistant_message")
            .iter()
            .any(|a| a.to_uppercase().contains("BLUE"))
    );

    // 7. Stop, then a message continues the same session in a new server.
    hub.stop(&s.id).await?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let gone = hub.summary(&s.id).await;
    println!(
        "7. stopped: liveness={:?} status={:?}",
        gone.as_ref().map(|x| x.liveness),
        gone.as_ref().map(|x| x.status.clone())
    );
    let r = hub
        .send_message(&s.id, "Which single word did you reply with first in this conversation? Answer with that word only.", Some("cmd-resume"))
        .await;
    println!("   send (resumes): {:?}", r.map_err(|e| e.to_string()));
    let ev = wait_state_after_start(&mut rx, &hub, &["idle", "interrupted"], &none, started).await;
    let answers = texts(&ev, "assistant_message");
    println!(
        "   answers after resume: {answers:?} -> remembers: {}",
        answers.iter().any(|a| a.to_uppercase().contains("PELICAN"))
    );
    let after = hub.summary(&s.id).await;
    println!(
        "   same id {} live={:?} native={:?} title={:?}",
        s.id,
        after.as_ref().map(|x| x.liveness),
        after.as_ref().map(|x| x.native_id.clone()),
        after.as_ref().and_then(|x| x.title.clone())
    );
    let events = hub.events(&s.id, None, None, 500).await?;
    println!(
        "   events in the log: {}",
        events["events"].as_array().map_or(0, Vec::len)
    );
    // 6. Interrupt a long answer.
    hub.send_message(
        &s.id,
        "Write a numbered list of 80 different birds, one per line, each with a sentence about it.",
        None,
    )
    .await?;
    let t0 = Instant::now();
    loop {
        let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(60), rx.recv()).await else {
            break;
        };
        if ev.topic == "session.event"
            && matches!(
                ev.data["kind"].as_str(),
                Some("assistant_message" | "reasoning")
            )
        {
            break;
        }
        if t0.elapsed() > Duration::from_secs(60) {
            break;
        }
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    println!(
        "6. interrupt: {:?}",
        hub.interrupt(&s.id).await.map_err(|e| e.to_string())
    );
    let ev = wait_state(&mut rx, &hub, &["idle", "interrupted"], &none, started).await;
    let last = ev
        .iter()
        .rev()
        .find(|e| e["kind"] == "status")
        .map(|e| e["data"].clone());
    println!(
        "   final status: {last:?}; summary status {:?}",
        hub.summary(&s.id).await.map(|x| x.status)
    );

    // 5. Slash command.
    hub.send_message(&s.id, "/compact", Some("cmd-compact"))
        .await?;
    let ev = wait_state_after_start(&mut rx, &hub, &["idle", "interrupted"], &none, started).await;
    println!("5. /compact: system rows {:?}", texts(&ev, "system"));

    hub.stop(&s.id).await?;

    // 8. Fork.
    let f = hub
        .create_managed(CreateSession {
            agent: "opencode".into(),
            cwd: String::new(),
            prompt: Some("Reply with the word FORKED.".into()),
            model: Some(model.clone()),
            permission_mode: None,
            resume_from: Some(s.id.clone()),
            mode: Some("fork".into()),
            effort: None,
        })
        .await;
    match f {
        Ok(f) => {
            println!("8. fork {} (from {})", f.id, s.id);
            let ev =
                wait_state_after_start(&mut rx, &hub, &["idle", "interrupted"], &none, started)
                    .await;
            println!("   answers: {:?}", texts(&ev, "assistant_message"));
            let fe = hub.events(&f.id, None, None, 500).await?;
            println!(
                "   fork log has the history: {} events",
                fe["events"].as_array().map_or(0, Vec::len)
            );
            hub.stop(&f.id).await?;
        }
        Err(e) => println!("8. fork failed: {e}"),
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    println!("done in {:.1}s", started.elapsed().as_secs_f32());
    Ok(())
}

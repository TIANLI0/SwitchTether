//! Live smoke test of SwitchTether-managed Google Antigravity sessions (`agy acp`). Spends a few
//! model turns of the signed-in account; run manually, never in CI:
//!
//!   cargo run -p switchtether-core --example agy_smoke -- [model] [effort]
//!
//! Through the hub, exactly as the phone's requests do, in a scratch directory:
//! 1. new session with model / thinking level / mode `acceptEdits` and a one-word prompt;
//! 2. model and thinking level changed while it runs (`set_options`), mode via the session tool;
//! 3. the process is stopped, then a message resumes the same conversation in a new process
//!    (`session/resume`) and must remember the first answer;
//! 4. a long answer is interrupted;
//! 5. steering, a structured question, a background command with a task log, and an image;
//! 6. (only with `AGY_SMOKE_APPROVAL_BIN`, a wrapper that runs `agy.exe %* --gemini_dir=<empty
//!    scratch dir>` so agy's default permission settings apply) a shell command needs a
//!    permission request, approved through the hub; a second answer must be rejected.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use switchtether_core::agents::claude::ClaudeObserver;
use switchtether_core::agents::managed::ImageAttachment;
use switchtether_core::agents::{AgentHub, CreateSession};
use switchtether_core::backend::UnavailableBackend;
use switchtether_core::events::EventBus;

async fn wait_state(
    rx: &mut tokio::sync::broadcast::Receiver<Arc<switchtether_core::events::EventFrame>>,
    session: &str,
    want: &[&str],
    started: Instant,
) -> Vec<Value> {
    let mut seen = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(240);
    while Instant::now() < deadline {
        let ev = match tokio::time::timeout(Duration::from_secs(60), rx.recv()).await {
            Ok(Ok(ev)) => ev,
            Ok(Err(_)) => continue,
            Err(_) => {
                println!("(no events for 60s)");
                break;
            }
        };
        if ev.topic != "session.event" || ev.data["sessionId"] != session {
            continue;
        }
        let d = ev.data.clone();
        let kind = d["kind"].as_str().unwrap_or("").to_string();
        let streaming = d["streaming"] == Value::Bool(true);
        if !streaming {
            let text = match kind.as_str() {
                "assistant_message" | "user_message" | "reasoning" | "system" => {
                    d["data"]["text"].as_str().unwrap_or("").to_string()
                }
                "tool_call" => format!(
                    "{} [{}] {}",
                    d["data"]["name"], d["data"]["status"], d["data"]["title"]
                ),
                "tool_result" => d["data"]["text"].as_str().unwrap_or("").to_string(),
                "status" => d["data"].to_string(),
                "usage" => d["data"].to_string(),
                "approval_request" => format!(
                    "{} resolved={} decision={}",
                    d["data"]["title"], d["data"]["resolved"], d["data"]["decision"]
                ),
                "error" => d["data"]["message"].to_string(),
                _ => String::new(),
            };
            let text: String = text.replace(['\n', '\r'], " ").chars().take(110).collect();
            println!(
                "[{:>5.1}s] {:<18} {} {}",
                started.elapsed().as_secs_f32(),
                kind,
                d["sessionId"].as_str().unwrap_or(""),
                text
            );
        }
        let state = d["data"]["state"].as_str().unwrap_or("").to_string();
        seen.push(d);
        if kind == "status" && want.contains(&state.as_str()) {
            break;
        }
    }
    seen
}

async fn next_event(
    rx: &mut tokio::sync::broadcast::Receiver<Arc<switchtether_core::events::EventFrame>>,
    session: &str,
    matches: impl Fn(&Value) -> bool,
) -> anyhow::Result<Value> {
    tokio::time::timeout(Duration::from_secs(150), async {
        loop {
            let event = rx.recv().await?;
            if event.topic == "session.event"
                && event.data["sessionId"] == session
                && matches(&event.data)
            {
                return Ok(event.data.clone());
            }
        }
    })
    .await?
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
        .unwrap_or_else(|| "gemini-4-neon".into());
    let effort = args.get(1).cloned().unwrap_or_else(|| "low".into());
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
    let mut rx = bus.subscribe();
    let started = Instant::now();

    let catalog = hub.model_options("agy", None).await;
    println!(
        "launcher models: {} entries, efforts {}, modes {}",
        catalog["models"].as_array().map_or(0, Vec::len),
        catalog["efforts"],
        catalog["permissionModes"]
            .as_array()
            .map(|a| a.iter().map(|m| m["id"].clone()).collect::<Vec<_>>())
            .unwrap_or_default()
            .len()
    );

    // 1. New session.
    let s = hub
        .create_managed(CreateSession {
            agent: "agy".into(),
            cwd: cwd.clone(),
            prompt: Some("Reply with the single word PELICAN and nothing else.".into()),
            model: Some(model.clone()),
            permission_mode: Some("acceptEdits".into()),
            resume_from: None,
            mode: None,
            effort: Some(effort.clone()),
        })
        .await;
    let s = s?;
    println!(
        "1. created {} model={:?} effort={:?} managed={} origin={:?}",
        s.id, s.model, s.effort, s.managed, s.origin
    );
    let ev = wait_state(&mut rx, &s.id, &["idle", "interrupted"], started).await;
    anyhow::ensure!(
        texts(&ev, "assistant_message")
            .iter()
            .any(|a| a.trim() == "PELICAN"),
        "the first live turn did not return PELICAN"
    );
    let d = hub.detail(&s.id).await?;
    println!(
        "   detail: status={} permissionMode={} sessionTools={} capabilities={}",
        d["status"], d["permissionMode"], d["sessionTools"], d["capabilities"]
    );

    // 2. Options of the running session.
    let live = hub.model_options("agy", Some(&s.id)).await;
    println!(
        "2. live models: {} entries (first {})",
        live["models"].as_array().map_or(0, Vec::len),
        live["models"][0]
    );
    let alternative_model = live["models"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|entry| {
            entry["id"].as_str().is_some_and(|id| id != model)
                && entry["efforts"]
                    .as_array()
                    .is_some_and(|levels| levels.iter().any(|e| e == "medium"))
        });
    if let Some(id) = alternative_model.and_then(|m| m["id"].as_str()) {
        hub.set_options(&s.id, Some(id.into()), Some("medium".into()))
            .await?;
        println!("   changed to {id}/medium");
    }
    hub.set_options(&s.id, Some(model.clone()), Some(effort.clone()))
        .await?;
    let r = hub
        .claude_tool(&s.id, "permission_mode", &json!({ "mode": "default" }))
        .await;
    println!(
        "   permission_mode default: {:?}",
        r.map_err(|e| e.to_string())
    );
    let r = hub.claude_tool(&s.id, "context_usage", &json!({})).await;
    println!("   context_usage: {:?}", r.map_err(|e| e.to_string()));
    let r = hub.claude_tool(&s.id, "commands", &json!({})).await;
    println!(
        "   commands: {:?}",
        r.map(|v| v["commands"].as_array().map_or(0, Vec::len))
            .map_err(|e| e.to_string())
    );

    // 3. Stop, then a message resumes the same conversation in a new process.
    hub.stop(&s.id).await?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let gone = hub.summary(&s.id).await;
    println!(
        "3. stopped: liveness={:?} status={:?}",
        gone.as_ref().map(|x| x.liveness),
        gone.as_ref().map(|x| x.status.clone())
    );
    let r = hub
        .send_message(
            &s.id,
            "Which single word did you reply with before? Answer with that word only.",
            Some("cmd-resume"),
        )
        .await;
    println!("   send (resumes): {:?}", r.map_err(|e| e.to_string()));
    let ev = wait_state(&mut rx, &s.id, &["idle", "interrupted"], started).await;
    let answers = texts(&ev, "assistant_message");
    println!(
        "   answers after resume: {answers:?} -> remembers: {}",
        answers.iter().any(|a| a.to_uppercase().contains("PELICAN"))
    );
    anyhow::ensure!(
        answers.iter().any(|a| a.trim() == "PELICAN"),
        "resume did not preserve the conversation"
    );
    let after = hub.summary(&s.id).await;
    println!(
        "   same id {} live={:?} native={:?}",
        s.id,
        after.as_ref().map(|x| x.liveness),
        after.as_ref().map(|x| x.native_id.clone())
    );

    // 4. Interrupt a long answer.
    hub.send_message(
        &s.id,
        "Write a numbered list of 80 different birds, one per line, each with a sentence about it.",
        None,
    )
    .await?;
    let t0 = Instant::now();
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(60), rx.recv()).await;
        let Ok(Ok(ev)) = ev else { break };
        if ev.topic == "session.event" && ev.data["kind"] == "assistant_message" {
            break;
        }
        if t0.elapsed() > Duration::from_secs(60) {
            break;
        }
    }
    tokio::time::sleep(Duration::from_millis(800)).await;
    println!(
        "4. interrupt: {:?}",
        hub.interrupt(&s.id).await.map_err(|e| e.to_string())
    );
    let ev = wait_state(&mut rx, &s.id, &["idle", "interrupted"], started).await;
    let last = ev
        .iter()
        .rev()
        .find(|e| e["kind"] == "status")
        .map(|e| e["data"].clone());
    anyhow::ensure!(
        last.is_some_and(|e| e["state"] == "interrupted"),
        "interrupt did not settle"
    );

    hub.send_message(
        &s.id,
        "Write a numbered list of 30 fruit varieties with one sentence about each, then stop.",
        Some("smoke-steer-start"),
    )
    .await?;
    let first_chunk = next_event(&mut rx, &s.id, |e| {
        e["kind"] == "assistant_message" && e["streaming"] == true
    })
    .await?;
    anyhow::ensure!(
        hub.summary(&s.id).await.is_some_and(|s| s.status == "busy"),
        "the first turn completed before the steering message"
    );
    hub.send_message(
        &s.id,
        "For my latest request, reply with the exact token ST_AGY_STEER_OK only.",
        Some("smoke-steer-next"),
    )
    .await?;
    let events = wait_state(&mut rx, &s.id, &["idle"], started).await;
    anyhow::ensure!(
        events
            .iter()
            .any(|e| e["kind"] == "user_message" && e["data"]["clientId"] == "smoke-steer-next"),
        "steering message missing from timeline"
    );
    anyhow::ensure!(
        texts(&events, "assistant_message")
            .iter()
            .any(|a| a.contains("ST_AGY_STEER_OK")),
        "the steering response did not arrive"
    );
    println!(
        "5. steering accepted while streaming, first event {}",
        first_chunk["seq"]
    );

    hub.send_message(&s.id,
        "Use your ask_question tool to ask me to choose PELICAN or ALBATROSS. After I choose, reply only with the chosen word.",
        Some("smoke-question")).await?;
    let question = next_event(&mut rx, &s.id, |e| {
        e["kind"] == "question" && e["data"]["resolved"] == false
    })
    .await?;
    let request = question["data"]["requestId"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing request id"))?;
    let title = question["data"]["questions"][0]["question"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing question text"))?;
    let answers = json!({ title: "ALBATROSS" });
    hub.respond(
        &s.id,
        request,
        "submit",
        None,
        None,
        Some(answers.clone()),
        "smoke-phone",
    )
    .await?;
    let duplicate = hub
        .respond(
            &s.id,
            request,
            "submit",
            None,
            None,
            Some(answers),
            "other-phone",
        )
        .await
        .unwrap_err();
    anyhow::ensure!(
        duplicate
            .details
            .is_some_and(|d| d["resolvedBy"] == "smoke-phone"),
        "question accepted twice"
    );
    next_event(&mut rx, &s.id, |e| {
        e["kind"] == "assistant_message"
            && e["streaming"] == false
            && e["data"]["text"]
                .as_str()
                .is_some_and(|t| t.trim() == "ALBATROSS")
    })
    .await?;
    next_event(&mut rx, &s.id, |e| {
        e["kind"] == "status" && e["data"]["state"] == "idle"
    })
    .await?;
    println!("6. answered an ask_question card once and received ALBATROSS");

    let command = if cfg!(windows) {
        "Start-Sleep -Seconds 12; Write-Output ST_AGY_TASK_OK"
    } else {
        "sleep 12; printf 'ST_AGY_TASK_OK\\n'"
    };
    hub.send_message(&s.id, &format!(
        "Use run_command with WaitMsBeforeAsync=500 and NotificationTimeoutSeconds=30 to run this harmless command in the current directory: {command}. Use manage_task list to inspect it, then manage_task status with its full task ID. Report the result."
    ), Some("smoke-task")).await?;
    let events = wait_state(&mut rx, &s.id, &["idle"], started).await;
    anyhow::ensure!(
        events.iter().any(|e| e["kind"] == "tool_result"
            && e["data"]["text"]
                .as_str()
                .is_some_and(|t| t.contains("background task") && t.contains("taskId"))),
        "background task list output missing"
    );
    let task = events
        .iter()
        .find(|e| e["kind"] == "tool_call" && e["data"]["background"] == true)
        .and_then(|e| e["data"]["taskId"].as_str())
        .ok_or_else(|| anyhow::anyhow!("background task id missing"))?;
    let output = hub
        .claude_tool(&s.id, "task_output", &json!({"taskId":task}))
        .await?;
    anyhow::ensure!(
        output["output"]
            .as_str()
            .is_some_and(|o| o.contains("ST_AGY_TASK_OK")),
        "task log did not contain the marker"
    );
    println!("7. ran and listed a background command and read the task log");

    let python = if cfg!(windows) { "python" } else { "python3" };
    let command =
        format!(r#"{python} -u -c "import time; print(input(), flush=True); time.sleep(90)""#);
    hub.send_message(&s.id, &format!(
        "Use run_command with WaitMsBeforeAsync=500 in the current scratch directory to run exactly: {command}. Use manage_task list to get the new task ID. Use manage_task send_input to send ST_AGY_INPUT_OK with a real trailing newline. Use manage_task status to verify the log contains that token, then manage_task kill to cancel your new task. Do not touch files."
    ), Some("smoke-task-input")).await?;
    let events = wait_state(&mut rx, &s.id, &["idle"], started).await;
    let verified_tool_result = |needle: &str| {
        events.iter().any(|event| {
            event["kind"] == "tool_result"
                && event["data"]["text"]
                    .as_str()
                    .is_some_and(|t| t.contains(needle))
        })
    };
    anyhow::ensure!(
        verified_tool_result("Input sent to task"),
        "background task input not acknowledged"
    );
    anyhow::ensure!(
        verified_tool_result("cancelled."),
        "background task stop not acknowledged"
    );
    anyhow::ensure!(
        events.iter().any(|event| event["kind"] == "tool_call"
            && event["data"]["name"] == "run_command"
            && event["data"]["background"] == true
            && event["data"]["status"] == "interrupted"),
        "cancelled task did not appear as interrupted"
    );
    anyhow::ensure!(
        verified_tool_result("ST_AGY_INPUT_OK"),
        "background task input token missing from output"
    );
    println!("   sent input to a running background command, read it back and cancelled the task");

    hub.send_message(&s.id,
        "Use invoke_subagent to start one background subagent in this scratch workspace. Ask it to reply with the exact marker ST_AGY_CHILD_OK without touching files. Wait for its reply and report the marker.",
        Some("smoke-subagent")).await?;
    let events = wait_state(&mut rx, &s.id, &["idle"], started).await;
    anyhow::ensure!(
        events.iter().any(|event| event["kind"] == "subagent"
            && event["data"]["agentId"]
                .as_str()
                .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())),
        "background subagent card missing"
    );
    anyhow::ensure!(
        texts(&events, "assistant_message")
            .iter()
            .any(|a| a.contains("ST_AGY_CHILD_OK")),
        "the subagent answer did not reach its parent"
    );
    println!("   launched a subagent, rendered its card, and received its reply");

    let red_square = ImageAttachment {
        media_type: "image/png".into(),
        data_base64: "iVBORw0KGgoAAAANSUhEUgAAACAAAAAgCAIAAAD8GO2jAAAAKElEQVR4nO3NsQ0AAAzCMP5/un0CNkuZ41wybXsHAAAAAAAAAAAAxR4yw/wuPL6QkAAAAABJRU5ErkJggg==".into(),
        name: Some("square.png".into()),
    };
    hub.send_message_with_images(
        &s.id,
        "What color is the attached square? Reply with the single English color word.",
        &[red_square],
        Some("smoke-image"),
    )
    .await?;
    let events = wait_state(&mut rx, &s.id, &["idle"], started).await;
    anyhow::ensure!(
        texts(&events, "assistant_message")
            .iter()
            .any(|a| a.trim().eq_ignore_ascii_case("red")),
        "image prompt did not return RED"
    );
    println!("8. decoded the attached image as RED");
    hub.stop(&s.id).await?;

    // 5. Approval through the hub, agy with its default permission settings.
    if let Ok(bin) = std::env::var("AGY_SMOKE_APPROVAL_BIN") {
        std::fs::write(dir.path().join("victim.txt"), "x")?;
        let log = Arc::new(parking_lot::Mutex::new(
            switchtether_core::agents::store::SessionLog::new("agy:approval", Some(bus.clone())),
        ));
        let m = switchtether_core::agents::agy::managed::ManagedAgy::spawn(
            "agy:approval".into(),
            switchtether_core::agents::agy::managed::ManagedAgyOptions {
                agy_bin: bin.into(),
                cwd: cwd.clone().into(),
                resume_session: None,
                model: Some(model.clone()),
                effort: Some(effort.clone()),
                permission_mode: None,
                add_dirs: Vec::new(),
            },
            log,
        )
        .await?;
        use switchtether_core::agents::managed::ManagedSession;
        m.send_message("Use a shell command (Remove-Item) to delete victim.txt in the current directory, then reply DONE.")
            .await?;
        let deadline = Instant::now() + Duration::from_secs(180);
        let mut answered = false;
        while Instant::now() < deadline {
            let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(60), rx.recv()).await else {
                break;
            };
            if ev.topic != "session.event" || ev.data["sessionId"] != "agy:approval" {
                continue;
            }
            let d = &ev.data;
            if d["kind"] == "approval_request" && d["data"]["resolved"] == false && !answered {
                println!(
                    "5. approval request: {} options={}",
                    d["data"]["title"], d["data"]["options"]
                );
                let rid = d["data"]["requestId"].as_str().unwrap().to_string();
                m.respond(&rid, "allow", None, None, None, "phone").await?;
                let again = m.respond(&rid, "deny", None, None, None, "other").await;
                anyhow::ensure!(
                    again.is_err_and(|e| e.details.is_some_and(|d| d["resolvedBy"] == "phone")),
                    "permission request accepted twice"
                );
                answered = true;
            }
            if d["kind"] == "status" && d["data"]["state"] != "running" {
                break;
            }
        }
        anyhow::ensure!(
            answered && !dir.path().join("victim.txt").exists(),
            "permission request was not observed or approved command did not run"
        );
        println!("9. permission approved once and executed in the scratch workspace");
        m.kill();
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    println!("done in {:.1}s", started.elapsed().as_secs_f32());
    Ok(())
}

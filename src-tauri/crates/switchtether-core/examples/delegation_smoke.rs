//! Live smoke test of delegation (docs/PROTOCOL.md §7.16). Spends a few model turns; run
//! manually, never in CI:
//!
//!   cargo run -p switchtether-core --example delegation_smoke -- \
//!       [parent agent] [parent model] [child agent] [child model] [child effort]
//!
//! Defaults: OpenCode with its free `opencode/deepseek-v4.1-flash-free` for both sides.
//! In a scratch git repository, through the hub exactly as the phone's requests do:
//! 1. a parent session is told a word to remember;
//! 2. `config.txt` is changed (uncommitted);
//! 3. a task is delegated to the child agent with the last turns and the uncommitted diff as
//!    context and `returnMode: auto`;
//! 4. the delegation row is followed to `completed`, the answer is returned to the parent
//!    automatically, and the parent answers it;
//! 5. what each side's timeline shows is printed (the child's task and context files, the
//!    parent's `delegation` row and the returned answer).
//!
//! Approval requests are allowed automatically.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use switchtether_core::agents::claude::ClaudeObserver;
use switchtether_core::agents::delegation::{ContextRequest, DelegateRequest};
use switchtether_core::agents::{AgentHub, CreateSession};
use switchtether_core::backend::UnavailableBackend;
use switchtether_core::events::EventBus;
use tokio_util::sync::CancellationToken;

fn default_model(agent: &str) -> Option<String> {
    match agent {
        "opencode" => Some("opencode/deepseek-v4.1-flash-free".into()),
        "claude_code" => Some("haiku".into()),
        _ => None,
    }
}

async fn events(hub: &AgentHub, id: &str) -> Vec<Value> {
    hub.events(id, None, None, 500)
        .await
        .ok()
        .and_then(|v| v["events"].as_array().cloned())
        .unwrap_or_default()
}

/// Waits until session `id` is idle after having said something new (more assistant messages
/// than `before`).
async fn wait_answer(hub: &AgentHub, id: &str, before: usize, started: Instant) -> bool {
    let deadline = Instant::now() + Duration::from_secs(300);
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let n = events(hub, id)
            .await
            .iter()
            .filter(|e| e["kind"] == "assistant_message" && e["parentId"].is_null())
            .count();
        let status = hub.summary(id).await.map(|s| s.status).unwrap_or_default();
        if n > before && matches!(status.as_str(), "idle" | "completed") {
            println!("[{:>5.1}s] {id} answered", started.elapsed().as_secs_f32());
            return true;
        }
    }
    false
}

fn assistant_count(evs: &[Value]) -> usize {
    evs.iter()
        .filter(|e| e["kind"] == "assistant_message" && e["parentId"].is_null())
        .count()
}

fn short(v: &Value, n: usize) -> String {
    let s = match v.as_str() {
        Some(s) => s.to_string(),
        None => v.to_string(),
    };
    s.replace(['\n', '\r'], " ⏎ ").chars().take(n).collect()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |i: usize| args.get(i).cloned().filter(|a| !a.is_empty() && a != "-");
    let parent_agent = arg(0).unwrap_or_else(|| "opencode".into());
    let parent_model = arg(1).or_else(|| default_model(&parent_agent));
    let child_agent = arg(2).unwrap_or_else(|| "opencode".into());
    let child_model = arg(3).or_else(|| default_model(&child_agent));
    let child_effort = arg(4);

    let bus = EventBus::new(10_000);
    let hub = AgentHub::new(
        bus.clone(),
        Arc::new(UnavailableBackend),
        ClaudeObserver::detect(),
    );
    let data = tempfile::tempdir()?;
    hub.set_attachment_root(data.path().join("attachments"));
    hub.set_delegations_file(data.path().join("delegations.json"));
    let cancel = CancellationToken::new();
    hub.start_tailer(cancel.clone());

    // Approve whatever the agents ask (the "phone").
    {
        let hub = hub.clone();
        let mut rx = bus.subscribe();
        tokio::spawn(async move {
            while let Ok(f) = rx.recv().await {
                if f.topic == "session.event"
                    && f.data["kind"] == "approval_request"
                    && f.data["data"]["resolved"] == false
                {
                    let sid = f.data["sessionId"].as_str().unwrap_or_default().to_string();
                    let rid = f.data["data"]["requestId"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    println!(
                        "  (approving {} in {sid})",
                        short(&f.data["data"]["title"], 80)
                    );
                    let _ = hub
                        .respond(&sid, &rid, "allow", None, None, None, "phone")
                        .await;
                }
            }
        });
    }

    // A scratch git repository with an uncommitted change.
    let dir = tempfile::tempdir()?;
    let cwd = std::fs::canonicalize(dir.path())?
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_string();
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args([
                "-c",
                "user.name=smoke",
                "-c",
                "user.email=smoke@example.invalid",
            ])
            .args(args)
            .current_dir(&cwd)
            .output()
    };
    std::fs::write(dir.path().join("config.txt"), "timeout = 30\n")?;
    git(&["init", "-q"])?;
    git(&["add", "."])?;
    git(&["commit", "-qm", "init"])?;
    std::fs::write(dir.path().join("config.txt"), "timeout = 90\n")?;

    let started = Instant::now();
    println!("parent: {parent_agent} {parent_model:?}; child: {child_agent} {child_model:?} {child_effort:?}; cwd {cwd}");

    // 1. The parent session.
    let parent = hub
        .create_managed(CreateSession {
            agent: parent_agent.clone(),
            cwd: cwd.clone(),
            prompt: Some(
                "Remember this word for later: PERSIMMON. Reply with the single word OK.".into(),
            ),
            model: parent_model,
            permission_mode: None,
            resume_from: None,
            mode: None,
            effort: None,
        })
        .await
        .map_err(|e| anyhow::anyhow!("parent: {}", e.message))?;
    println!("parent session {}", parent.id);
    anyhow::ensure!(
        wait_answer(&hub, &parent.id, 0, started).await,
        "parent did not answer"
    );
    let parent_answers = assistant_count(&events(&hub, &parent.id).await);

    // 3. Delegate.
    let view = hub
        .delegate(
            &parent.id,
            DelegateRequest {
                agent: child_agent.clone(),
                task: "From the files you were given: which word was the other session asked to remember, and what is the new timeout in config.txt? Answer in one short line.".into(),
                model: child_model,
                effort: child_effort,
                permission_mode: None,
                context: ContextRequest {
                    recent_turns: 2,
                    turn_diff: true,
                    uncommitted: true,
                },
                attachments: vec![],
                return_mode: Some("auto".into()),
            },
            "smoke-device",
        )
        .await
        .map_err(|e| anyhow::anyhow!("delegate: {} {:?}", e.message, e.details))?;
    let child = view["childSessionId"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    println!(
        "delegated {} -> {child} (context {})",
        view["delegationId"], view["context"]
    );

    // 4. Follow the row.
    let deadline = Instant::now() + Duration::from_secs(300);
    let mut last = String::new();
    let mut row = Value::Null;
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(400)).await;
        row = hub.delegations_of(&parent.id)["items"][0].clone();
        let status = row["status"].as_str().unwrap_or_default().to_string();
        if status != last {
            println!(
                "[{:>5.1}s] delegation {status}",
                started.elapsed().as_secs_f32()
            );
            last = status.clone();
        }
        if matches!(status.as_str(), "completed" | "failed" | "interrupted")
            && (status != "completed" || !row["returnedAtMs"].is_null())
        {
            break;
        }
    }
    println!("result: {}", short(&row["result"], 300));
    println!("error: {}", row["error"]);
    println!("returnedAtMs: {}", row["returnedAtMs"]);
    let returned = !row["returnedAtMs"].is_null();
    if returned {
        wait_answer(&hub, &parent.id, parent_answers, started).await;
    }

    // 5. What the timelines show.
    let cevs = events(&hub, &child).await;
    if let Some(first) = cevs.iter().find(|e| e["kind"] == "user_message") {
        println!("\nchild's first message:");
        println!("  text: {}", short(&first["data"]["text"], 200));
        println!("  delegation: {}", first["data"]["delegation"]);
        for a in first["data"]["attachments"]
            .as_array()
            .into_iter()
            .flatten()
        {
            println!("  file: {}", a["name"]);
        }
    }
    let summary = hub.summary(&child).await;
    println!(
        "child summary delegatedFrom: {}",
        json!(summary.and_then(|s| s.delegated_from))
    );
    let pevs = events(&hub, &parent.id).await;
    println!("\nparent timeline:");
    for e in &pevs {
        if !e["parentId"].is_null() || e["streaming"] == true {
            continue;
        }
        let kind = e["kind"].as_str().unwrap_or_default();
        let text = match kind {
            "delegation" => format!(
                "{} {} result={}",
                e["data"]["agent"],
                e["data"]["status"],
                short(&e["data"]["result"], 80)
            ),
            "user_message" if !e["data"]["delegationResult"].is_null() => format!(
                "RETURNED from {} task={} result={}",
                e["data"]["delegationResult"]["agent"],
                short(&e["data"]["delegationResult"]["task"], 50),
                short(&e["data"]["delegationResult"]["result"], 80)
            ),
            "user_message" | "assistant_message" => short(&e["data"]["text"], 120),
            _ => continue,
        };
        println!("  #{:<3} {kind:<18} {text}", e["seq"]);
    }

    hub.shutdown();
    cancel.cancel();
    let ok = row["status"] == "completed" && returned;
    println!("\n{}", if ok { "SMOKE OK" } else { "SMOKE FAILED" });
    if !ok {
        std::process::exit(1);
    }
    Ok(())
}

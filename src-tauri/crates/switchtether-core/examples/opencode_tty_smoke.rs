//! Live smoke test of `st-opencode`: the real OpenCode TUI inside switchtether-shim (headless
//! ConPTY / PTY), attached to an in-process attach broker and hub. Spends a few model turns of
//! the signed-in OpenCode; run manually, never in CI:
//!
//!   cargo build -p switchtether-shim
//!   cargo run -p switchtether-core --example opencode_tty_smoke -- [provider/model]
//!
//! 1. the TUI starts (no session yet); the first phone message is typed into the TUI;
//! 2. the conversation is matched and from then on controlled through the TUI's own server:
//!    a phone message runs a turn, a permission request is approved from the phone;
//! 3. the TUI is closed: the session ends, the process is never killed by SwitchTether.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use switchtether_core::agents::claude::ClaudeObserver;
use switchtether_core::agents::{AgentHub, SessionQuery};
use switchtether_core::attach::AttachBroker;
use switchtether_core::backend::UnavailableBackend;
use switchtether_core::events::EventBus;
use switchtether_core::terminal::TerminalManager;
use tokio_util::sync::CancellationToken;

fn shim_path() -> std::path::PathBuf {
    let exe = std::env::current_exe().unwrap();
    let debug = exe.parent().unwrap().parent().unwrap();
    debug.join(if cfg!(windows) {
        "switchtether-shim.exe"
    } else {
        "switchtether-shim"
    })
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let model = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "opencode/deepseek-v4.1-flash-free".into());
    let dir = tempfile::tempdir()?;
    let cwd = std::fs::canonicalize(dir.path())?
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_string();
    let outside = tempfile::tempdir()?;
    let secret = outside.path().join("outside.txt");
    std::fs::write(&secret, "the outside word is MARMALADE\n")?;
    // An opencode.json in the scratch folder picks the model for the TUI.
    std::fs::write(
        dir.path().join("opencode.json"),
        format!("{{\"$schema\": \"https://opencode.ai/config.json\", \"model\": \"{model}\"}}"),
    )?;

    let bus = EventBus::new(10_000);
    let hub = AgentHub::new(
        bus.clone(),
        Arc::new(UnavailableBackend),
        ClaudeObserver::detect(),
    );
    let terms = TerminalManager::new(bus.clone(), None);
    let attach_file = dir.path().join("attach.json");
    let _broker = AttachBroker::start(
        hub.clone(),
        terms.clone(),
        attach_file.clone(),
        CancellationToken::new(),
    )
    .await?;
    let mut rx = bus.subscribe();
    let started = Instant::now();

    let mut child = tokio::process::Command::new(shim_path())
        .args(["tty", "opencode"])
        .current_dir(&cwd)
        .env("SWITCHTETHER_ATTACH_FILE", &attach_file)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()?;

    let mut tty = None;
    for _ in 0..200 {
        let (items, _) = hub.list(&SessionQuery::default()).await;
        if let Some(s) = items
            .into_iter()
            .find(|s| s.agent == "opencode" && s.terminal_id.is_some())
        {
            tty = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let tty = tty.expect("st-opencode session listed");
    println!(
        "1. tty session {} terminal={:?} origin={:?} managed={}",
        tty.id, tty.terminal_id, tty.origin, tty.managed
    );
    tokio::time::sleep(Duration::from_secs(8)).await; // let the TUI draw
    let r = hub
        .send_message(&tty.id, "Reply with the single word OTTER.", None)
        .await;
    println!(
        "   first message (typed into the TUI): {:?}",
        r.map_err(|e| e.to_string())
    );

    // Wait until the conversation is matched and controlled through the server.
    let mut controlled = false;
    for _ in 0..120 {
        let d = hub.detail(&tty.id).await?;
        if d["capabilities"]["approve"] == "PARTIAL"
            && d["nativeId"].as_str().is_some_and(|n| !n.is_empty())
            && d["sessionTools"].is_array()
        {
            println!(
                "   matched native={} caps={} sessionTools={}",
                d["nativeId"], d["capabilities"], d["sessionTools"]
            );
            controlled = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    println!("2. controlled through the TUI's server: {controlled}");
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut saw_otter = false;
    while Instant::now() < deadline && !saw_otter {
        let ev = hub.events(&tty.id, None, None, 200).await?;
        saw_otter = ev["events"].as_array().unwrap().iter().any(|e| {
            e["kind"] == "assistant_message"
                && e["data"]["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("OTTER"))
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    println!("   answer OTTER seen: {saw_otter}");

    if controlled {
        hub.send_message(
            &tty.id,
            &format!(
                "Use the read tool to read the file {} and tell me the outside word.",
                secret.display()
            ),
            Some("cmd-tty"),
        )
        .await?;
        let deadline = Instant::now() + Duration::from_secs(180);
        let mut approved = false;
        let mut answer = None;
        while Instant::now() < deadline && answer.is_none() {
            let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(60), rx.recv()).await else {
                break;
            };
            if ev.topic != "session.event" || ev.data["sessionId"] != tty.id.as_str() {
                continue;
            }
            let d = &ev.data;
            if d["kind"] == "approval_request" && d["data"]["resolved"] == false && !approved {
                let rid = d["data"]["requestId"].as_str().unwrap().to_string();
                println!(
                    "[{:>5.1}s] approval {} {}",
                    started.elapsed().as_secs_f32(),
                    d["data"]["toolName"],
                    d["data"]["title"]
                );
                let r = hub
                    .respond(&tty.id, &rid, "allow", None, None, None, "phone")
                    .await;
                println!(
                    "   approve from the phone: {:?}",
                    r.map(|_| "ok").map_err(|e| e.to_string())
                );
                approved = true;
            }
            if d["kind"] == "assistant_message" && d["streaming"] != Value::Bool(true) {
                let t = d["data"]["text"].as_str().unwrap_or_default().to_string();
                if t.to_uppercase().contains("MARMALADE") {
                    answer = Some(t);
                }
            }
        }
        println!("   approved={approved} answer={answer:?}");
        let ctx = hub
            .claude_tool(&tty.id, "context_usage", &serde_json::json!({}))
            .await;
        println!("   context_usage: {:?}", ctx.map_err(|e| e.to_string()));
    }

    // 3. Close the TUI (as the user would): the session ends.
    let _ = child.kill().await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    let s = hub.summary(&tty.id).await;
    println!(
        "3. after the TUI closed: liveness={:?} status={:?}",
        s.as_ref().map(|x| x.liveness),
        s.as_ref().map(|x| x.status.clone())
    );
    println!("done in {:.1}s", started.elapsed().as_secs_f32());
    Ok(())
}

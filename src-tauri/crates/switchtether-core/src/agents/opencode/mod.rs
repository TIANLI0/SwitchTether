//! OpenCode (`opencode`, sst/opencode) on the phone.
//!
//! - History and the live view of sessions the user runs on the computer come from OpenCode's own
//!   database, read-only ([`db`]); one [`mapper::OcMapper`] turns its messages and parts into
//!   SwitchTether events.
//! - Sessions the phone starts or continues run on SwitchTether's own `opencode serve` (OpenCode's
//!   documented headless HTTP server: the same API its TUI, web UI and SDK use), bound to
//!   127.0.0.1 with a random password ([`managed`]). They are OpenCode's ordinary sessions: stored
//!   in its database, listed by `opencode session list`, `/sessions` in the TUI and CC Switch.
//!
//! Nothing of the user's OpenCode configuration is written: the server loads it as usual.

pub mod db;
pub mod http;
#[cfg(test)]
mod hub_tests;
pub mod managed;
#[cfg(test)]
mod managed_tests;
pub mod mapper;
#[cfg(test)]
mod mapper_tests;

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

/// Rolling status row of a session (shared with the other adapters).
pub const STATUS_ID: &str = super::dsh::ROLLING_STATUS_ID;

/// Locate `opencode`: PATH (the login-shell PATH once the desktop has provided it), then the
/// usual install locations (the official install script, bun, npm).
pub fn find_opencode_bin() -> Option<PathBuf> {
    if let Some(p) = crate::util::which("opencode") {
        return Some(p);
    }
    let home = dirs::home_dir()?;
    let exe = if cfg!(windows) {
        "opencode.exe"
    } else {
        "opencode"
    };
    let mut candidates = vec![
        home.join(".opencode").join("bin").join(exe),
        home.join(".bun").join("bin").join(exe),
        home.join(".local").join("bin").join(exe),
    ];
    if cfg!(windows) {
        if let Some(appdata) = dirs::data_dir() {
            candidates.push(appdata.join("npm").join("opencode.cmd"));
        }
    } else {
        candidates.push(PathBuf::from("/opt/homebrew/bin/opencode"));
        candidates.push(PathBuf::from("/usr/local/bin/opencode"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// Effort ("variant") names are passed to OpenCode as one JSON string; keep them plain. Which
/// variants exist depends on the model (`low`/`medium`/`high`, `thinking`, `max`, …).
pub fn valid_variant(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 32
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// `provider/model` → (provider, model). A bare model id has no provider.
pub fn split_model(m: &str) -> Option<(String, String)> {
    let (p, id) = m.split_once('/')?;
    (!p.is_empty() && !id.is_empty()).then(|| (p.to_string(), id.to_string()))
}

/// `GET /config/providers` (`{providers: [{id, name, models: {id: {name, limit, variants,
/// status}}}], default}`) as the model list the phone's picker reads: one entry per model,
/// `provider/model` ids, the model's variants as effort levels.
pub fn models_from_providers(v: &Value) -> Value {
    let mut out: Vec<Value> = Vec::new();
    let default_of = |pid: &str| {
        v.pointer(&format!("/default/{pid}"))
            .and_then(Value::as_str)
            .map(String::from)
    };
    for p in v
        .get("providers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let pid = p.get("id").and_then(Value::as_str).unwrap_or_default();
        let pname = p.get("name").and_then(Value::as_str).unwrap_or(pid);
        let default = default_of(pid);
        let mut models: Vec<(&String, &Value)> = p
            .get("models")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .collect();
        models.sort_by(|a, b| a.0.cmp(b.0));
        for (mid, m) in models {
            if m.get("status").and_then(Value::as_str) == Some("deprecated") {
                continue;
            }
            out.push(model_entry(
                pid,
                pname,
                mid,
                m,
                default.as_deref() == Some(mid),
            ));
        }
    }
    json!({ "models": out })
}

fn model_entry(pid: &str, pname: &str, mid: &str, m: &Value, is_default: bool) -> Value {
    let name = m.get("name").and_then(Value::as_str).unwrap_or(mid);
    let mut variants: Vec<String> = m
        .get("variants")
        .and_then(Value::as_object)
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default();
    variants.sort_by_key(|v| (variant_rank(v), v.clone()));
    let mut e = json!({
        "value": format!("{pid}/{mid}"),
        "displayName": format!("{name} · {pname}"),
        "supportedEffortLevels": variants,
    });
    if variants.is_empty() {
        e["supportsEffort"] = json!(false);
    }
    let mut desc: Vec<String> = Vec::new();
    if let Some(c) = m.pointer("/limit/context").and_then(Value::as_u64) {
        desc.push(format!("{}k context", c / 1000));
    }
    if is_default {
        desc.push("provider default".into());
    }
    if !desc.is_empty() {
        e["description"] = json!(desc.join(" · "));
    }
    e
}

/// Order of effort variants in the picker: from least to most effort, unknown names last.
fn variant_rank(v: &str) -> u8 {
    match v {
        "none" => 0,
        "minimal" => 1,
        "low" => 2,
        "medium" => 3,
        "high" => 4,
        "xhigh" => 5,
        "max" => 6,
        "thinking" => 7,
        _ => 8,
    }
}

/// `opencode models --verbose` (a `provider/model` line, then the model's JSON) as the picker's
/// list. Read by a short probe when no session runs.
pub fn models_from_verbose(out: &str) -> Value {
    let mut models: Vec<Value> = Vec::new();
    let mut buf = String::new();
    let mut depth = 0i32;
    for line in out.lines() {
        if depth == 0 && !line.starts_with('{') {
            continue;
        }
        buf.push_str(line);
        buf.push('\n');
        depth += line.matches('{').count() as i32 - line.matches('}').count() as i32;
        if depth <= 0 {
            if let Ok(m) = serde_json::from_str::<Value>(&buf) {
                let pid = m.get("providerID").and_then(Value::as_str).unwrap_or("");
                let mid = m.get("id").and_then(Value::as_str).unwrap_or("");
                if !pid.is_empty() && !mid.is_empty() {
                    models.push(model_entry(pid, pid, mid, &m, false));
                }
            }
            buf.clear();
            depth = 0;
        }
    }
    json!({ "models": models })
}

/// The signed-in CLI's model list (`opencode models --verbose`), `None` when it cannot be read.
pub async fn list_models(bin: &Path) -> Option<Value> {
    let mut cmd = tokio::process::Command::new(bin);
    if let Some(path) = crate::util::child_path() {
        cmd.env("PATH", path);
    }
    cmd.args(["models", "--verbose"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = tokio::time::timeout(std::time::Duration::from_secs(45), cmd.output())
        .await
        .ok()?
        .ok()?;
    let v = models_from_verbose(&String::from_utf8_lossy(&out.stdout));
    (v["models"].as_array().is_some_and(|a| !a.is_empty())).then_some(v)
}

/// OpenCode's built-in commands the phone can run (handled by SwitchTether through the server's
/// API: `/compact` → summarize, `/undo` / `/redo` → revert / unrevert, `/share` / `/unshare`).
/// Custom commands, MCP prompts and skills come from the server (`GET /command`).
pub fn builtin_commands() -> Vec<Value> {
    [
        ("compact", "Compact the conversation (summarize it)", ""),
        ("undo", "Undo the last message and its file changes", ""),
        ("redo", "Redo what /undo removed", ""),
        ("share", "Share the session (creates a public link)", ""),
        ("unshare", "Stop sharing the session", ""),
    ]
    .iter()
    .map(|(n, d, h)| json!({ "name": n, "description": d, "argumentHint": h }))
    .collect()
}

/// `GET /command` entries (`{name, description, hints, source}`) as the phone's command list.
pub fn commands_from_server(v: &Value) -> Vec<Value> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let name = c.get("name").and_then(Value::as_str)?;
            let hint = c
                .get("hints")
                .and_then(Value::as_array)
                .map(|h| {
                    h.iter()
                        .filter_map(Value::as_str)
                        .filter(|x| *x != "$ARGUMENTS")
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .filter(|h| !h.is_empty())
                .or_else(|| {
                    (c.pointer("/hints/0").and_then(Value::as_str) == Some("$ARGUMENTS"))
                        .then(|| "<arguments>".to_string())
                })
                .unwrap_or_default();
            Some(json!({
                "name": name,
                "description": c.get("description").and_then(Value::as_str).unwrap_or_default(),
                "argumentHint": hint,
            }))
        })
        .collect()
}

/// The OpenCode agent (`build` / `plan`) and auto-approval for a permission mode
/// (`crate::agents::permission` ids):
/// - `default`: the `build` agent; OpenCode asks wherever the user's configuration says `ask`.
/// - `acceptEdits`: as default, edits are approved without asking.
/// - `plan`: OpenCode's read-only `plan` agent.
/// - `bypassPermissions`: every request is approved without asking (like `opencode --auto`).
pub fn agent_for_mode(mode: &str) -> &'static str {
    if mode == "plan" {
        "plan"
    } else {
        "build"
    }
}

/// Whether a permission request (`permission` name of OpenCode: `edit`, `bash`, `read`,
/// `external_directory`, `webfetch`, …) is approved without asking in `mode`.
pub fn auto_approves(mode: &str, permission: &str) -> bool {
    match mode {
        super::permission::FULL_ACCESS => true,
        "acceptEdits" => permission == "edit",
        _ => false,
    }
}

/// The text of a slash command the phone sent: (`name`, `arguments`).
pub fn parse_slash(text: &str) -> Option<(String, String)> {
    let t = text.trim_start();
    let rest = t.strip_prefix('/')?;
    let (name, args) = match rest.split_once(char::is_whitespace) {
        Some((n, a)) => (n, a.trim()),
        None => (rest.trim(), ""),
    };
    (!name.is_empty()
        && name.len() <= 80
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || "-_:.".contains(c)))
    .then(|| (name.to_string(), args.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn providers_become_the_picker_list() {
        let v = json!({
            "providers": [{
                "id": "opencode", "name": "OpenCode Zen",
                "models": {
                    "big-pickle": {"name": "Big Pickle", "limit": {"context": 200000}, "variants": {}},
                    "gpt-x": {"name": "GPT X", "variants": {"low": {}, "high": {}}},
                    "old": {"name": "Old", "status": "deprecated"}
                }
            }],
            "default": {"opencode": "big-pickle"}
        });
        let m = models_from_providers(&v);
        let list = m["models"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["value"], "opencode/big-pickle");
        assert_eq!(list[0]["supportsEffort"], false);
        assert!(list[0]["description"]
            .as_str()
            .unwrap()
            .contains("provider default"));
        assert_eq!(list[1]["supportedEffortLevels"], json!(["low", "high"]));
        let cat = crate::agents::model_catalog("opencode", &m);
        assert_eq!(cat["source"], "agent");
        assert_eq!(cat["models"][0]["efforts"], json!([]));
    }

    #[test]
    fn verbose_models_output_is_parsed() {
        let out = "opencode/a\n{\n  \"id\": \"a\",\n  \"providerID\": \"opencode\",\n  \"name\": \"A\",\n  \"variants\": {\"high\": {}}\n}\nopencode/b\n{\n  \"id\": \"b\",\n  \"providerID\": \"opencode\",\n  \"name\": \"B\"\n}\n";
        let m = models_from_verbose(out);
        let list = m["models"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["value"], "opencode/a");
        assert_eq!(list[0]["supportedEffortLevels"], json!(["high"]));
        assert_eq!(list[1]["supportsEffort"], false);
    }

    #[test]
    fn slash_commands_and_modes() {
        assert_eq!(
            parse_slash("/review  branch main"),
            Some(("review".into(), "branch main".into()))
        );
        assert_eq!(parse_slash("/compact"), Some(("compact".into(), "".into())));
        assert_eq!(parse_slash("not a command"), None);
        assert_eq!(parse_slash("/ spaced"), None);
        assert_eq!(agent_for_mode("plan"), "plan");
        assert_eq!(agent_for_mode("acceptEdits"), "build");
        assert!(auto_approves("acceptEdits", "edit"));
        assert!(!auto_approves("acceptEdits", "bash"));
        assert!(auto_approves("bypassPermissions", "bash"));
        assert!(!auto_approves("default", "edit"));
        assert_eq!(
            split_model("github-copilot/claude-sonnet-4.6"),
            Some(("github-copilot".into(), "claude-sonnet-4.6".into()))
        );
        assert!(valid_variant("high") && !valid_variant("a b"));
    }

    #[test]
    fn server_commands_keep_names_and_hints() {
        let v = json!([
            {"name": "init", "description": "create/update AGENTS.md", "hints": ["$ARGUMENTS"], "source": "command"},
            {"name": "xlsx", "description": "spreadsheets", "hints": [], "source": "skill"}
        ]);
        let c = commands_from_server(&v);
        assert_eq!(c[0]["name"], "init");
        assert_eq!(c[0]["argumentHint"], "<arguments>");
        assert_eq!(c[1]["argumentHint"], "");
    }
}

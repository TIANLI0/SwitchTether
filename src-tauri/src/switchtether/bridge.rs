//! [`CcSwitchBackend`] implementation over CC Switch's existing services.
//!
//! Every remote operation calls the same upstream service the desktop UI uses
//! (validation, atomic live-config writes, backups and conflict handling are
//! inherited). Secrets are redacted structurally here and again in the API
//! layer. Desktop UI/tray are refreshed after remote changes so both sides
//! show the same state.

use std::str::FromStr;

use async_trait::async_trait;
use serde_json::{json, Value};
use switchtether_core::backend::{BackendResult, CcSwitchBackend, IndexedSession, UsageQuery};
use tauri::{Emitter, Manager};

use crate::app_config::AppType;
use crate::services::{McpService, PromptService, ProviderService, SkillService};
use crate::store::AppState;

/// App types exposed to the phone, in display order.
const APP_TYPES: &[&str] = &[
    "claude",
    "codex",
    "gemini",
    "claude-desktop",
    "grokbuild",
    "opencode",
    "openclaw",
    "hermes",
    "pi",
    "mcode",
    "kimi",
    "dsh",
    "agy",
    "omp",
    "copilot",
    "workbuddy",
];

pub struct CcSwitchBridge {
    app: tauri::AppHandle,
}

impl CcSwitchBridge {
    pub fn new(app: tauri::AppHandle) -> Self {
        Self { app }
    }

    fn state(&self) -> Result<AppState, String> {
        self.app
            .try_state::<AppState>()
            .map(|s| s.inner().clone())
            .ok_or_else(|| "CC Switch is not initialised".to_string())
    }

    async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(AppState) -> Result<T, String> + Send + 'static,
    ) -> BackendResult<T> {
        let state = self.state()?;
        tokio::task::spawn_blocking(move || f(state))
            .await
            .map_err(|e| format!("task failed: {e}"))?
    }

    fn after_provider_change(&self, app_type: &AppType, provider_id: &str) {
        let proxy_enabled = crate::mode::current::is_proxy(app_type);
        let data = json!({
            "appType": app_type.as_str(),
            "proxyEnabled": proxy_enabled,
            "autoFailoverEnabled": false,
            "providerId": provider_id,
            "source": "remote",
        });
        let _ = self.app.emit("provider-switched", data);
        crate::tray::schedule_tray_refresh(&self.app);
    }
}

fn parse_app(app: &str) -> Result<AppType, String> {
    AppType::from_str(app).map_err(|e| e.to_string())
}

fn to_json<T: serde::Serialize>(v: T) -> Result<Value, String> {
    serde_json::to_value(v).map_err(|e| e.to_string())
}

/// JSON pointers of secret-bearing string leaves, with configured/hint.
pub fn secret_fields(config: &Value) -> Vec<Value> {
    fn walk(v: &Value, path: &str, out: &mut Vec<Value>) {
        match v {
            Value::Object(m) => {
                for (k, child) in m {
                    let p = format!("{path}/{}", k.replace('~', "~0").replace('/', "~1"));
                    if let Value::String(s) = child {
                        if ProviderService::is_sensitive_config_key(k)
                            || switchtether_core::redact::is_sensitive_key(k)
                        {
                            out.push(json!({
                                "field": p,
                                "name": k,
                                "configured": !s.trim().is_empty(),
                                "hint": switchtether_core::redact::mask_secret(s),
                            }));
                            continue;
                        }
                    }
                    walk(child, &p, out);
                }
            }
            Value::Array(a) => {
                for (i, child) in a.iter().enumerate() {
                    walk(child, &format!("{path}/{i}"), out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(config, "", &mut out);
    out
}

fn is_copilot(provider: &crate::provider::Provider) -> bool {
    crate::provider_kind::ProviderKind::of(provider)
        == Some(crate::provider_kind::ProviderKind::GitHubCopilot)
}

fn provider_view(p: &crate::provider::Provider, current: &str) -> Value {
    let mut settings = p.settings_config.clone();
    switchtether_core::redact::redact_json(&mut settings);
    json!({
        "id": p.id,
        "name": p.name,
        "category": p.category,
        "websiteUrl": p.website_url,
        "icon": p.icon,
        "notes": p.notes,
        "sortIndex": p.sort_index,
        "isCurrent": p.id == current,
        "settingsConfig": settings,
        "secretFields": secret_fields(&p.settings_config),
    })
}

#[async_trait]
impl CcSwitchBackend for CcSwitchBridge {
    fn available(&self) -> bool {
        self.app.try_state::<AppState>().is_some()
    }

    async fn app_types(&self) -> BackendResult<Value> {
        Ok(json!(APP_TYPES))
    }

    async fn providers(&self, app: &str) -> BackendResult<Value> {
        let app_type = parse_app(app)?;
        let app_name = app.to_string();
        self.blocking(move |state| {
            let list =
                ProviderService::list(&state, app_type.clone()).map_err(|e| e.to_string())?;
            let current = ProviderService::current(&state, app_type).unwrap_or_default();
            let providers: Vec<Value> = list.values().map(|p| provider_view(p, &current)).collect();
            Ok(json!({ "app": app_name, "currentId": current, "providers": providers }))
        })
        .await
    }

    async fn switch_provider(&self, app: &str, id: &str) -> BackendResult<Value> {
        let app_type = parse_app(app)?;
        let (a2, id2) = (app_type.clone(), id.to_string());
        let result = self
            .blocking(move |state| {
                crate::commands::switch_provider_internal(&state, a2, &id2)
                    .map_err(|e| e.to_string())
                    .and_then(to_json)
            })
            .await?;
        self.after_provider_change(&app_type, id);
        Ok(result)
    }

    async fn test_provider(&self, app: &str, id: &str) -> BackendResult<Value> {
        let app_type = parse_app(app)?;
        let app_for_db = app_type.clone();
        let id_owned = id.to_string();
        let provider = self
            .blocking(move |s| {
                let providers =
                    s.db.get_all_providers(&app_for_db)
                        .map_err(|e| e.to_string())?;
                providers
                    .get(&id_owned)
                    .cloned()
                    .ok_or_else(|| format!("provider {id_owned} not found"))
            })
            .await?;
        if is_copilot(&provider) {
            return Err(
                "Copilot connection tests need the desktop app (OAuth endpoint resolution)".into(),
            );
        }
        let r = crate::services::stream_check::StreamCheckService::check_with_retry(
            &app_type,
            &provider,
            &crate::services::stream_check::StreamCheckConfig::default(),
            None,
        )
        .await
        .map_err(|e| e.to_string())?;
        to_json(r)
    }

    async fn set_provider_credential(
        &self,
        app: &str,
        id: &str,
        field: &str,
        value: &str,
    ) -> BackendResult<Value> {
        let app_type = parse_app(app)?;
        let (a2, id2, field2, value2) = (
            app_type.clone(),
            id.to_string(),
            field.to_string(),
            value.to_string(),
        );
        self.blocking(move |state| {
            let list = ProviderService::list(&state, a2.clone()).map_err(|e| e.to_string())?;
            let mut provider = list
                .get(&id2)
                .cloned()
                .ok_or_else(|| format!("provider {id2} not found"))?;
            // Only existing secret fields can be written (no arbitrary config edits).
            let allowed = secret_fields(&provider.settings_config)
                .iter()
                .any(|f| f["field"].as_str() == Some(field2.as_str()));
            if !allowed {
                return Err("field is not a credential field of this provider".into());
            }
            let slot = provider
                .settings_config
                .pointer_mut(&field2)
                .ok_or_else(|| "field not found".to_string())?;
            *slot = Value::String(value2);
            ProviderService::update(&state, a2, None, provider).map_err(|e| e.to_string())?;
            Ok(json!({ "updated": true, "field": field2 }))
        })
        .await?;
        self.after_provider_change(&app_type, id);
        Ok(json!({ "updated": true }))
    }

    async fn usage_summary(&self, q: UsageQuery) -> BackendResult<Value> {
        self.blocking(move |s| {
            let total =
                s.db.get_usage_summary(
                    q.from,
                    q.to,
                    q.app.as_deref(),
                    q.provider.as_deref(),
                    q.model.as_deref(),
                )
                .map_err(|e| e.to_string())?;
            let by_app = s
                .db
                .get_usage_summary_by_app(q.from, q.to, q.provider.as_deref(), q.model.as_deref())
                .map_err(|e| e.to_string())?;
            Ok(json!({ "summary": to_json(total)?, "byApp": to_json(by_app)? }))
        })
        .await
    }

    async fn usage_trends(&self, q: UsageQuery) -> BackendResult<Value> {
        self.blocking(move |s| {
            s.db.get_daily_trends(
                q.from,
                q.to,
                q.app.as_deref(),
                q.provider.as_deref(),
                q.model.as_deref(),
            )
            .map_err(|e| e.to_string())
            .and_then(|v| to_json(v).map(|d| json!({ "days": d })))
            .map(|mut v| {
                // Bucket start (epoch ms) and the real token total, so phones label
                // buckets exactly like the desktop (desktop time zone).
                if let Some(days) = v["days"].as_array_mut() {
                    for d in days {
                        let start = d["date"]
                            .as_str()
                            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                            .map(|t| t.timestamp_millis());
                        let real = [
                            "totalInputTokens",
                            "totalOutputTokens",
                            "totalCacheReadTokens",
                            "totalCacheCreationTokens",
                        ]
                        .iter()
                        .map(|k| d[*k].as_u64().unwrap_or(0))
                        .sum::<u64>();
                        d["startMs"] = json!(start);
                        d["realTotalTokens"] = json!(real);
                    }
                }
                v["timeZone"] = json!(switchtether_core::util::desktop_time_zone().0);
                v
            })
        })
        .await
    }

    async fn usage_models(&self, q: UsageQuery) -> BackendResult<Value> {
        self.blocking(move |s| {
            s.db.get_model_stats(
                q.from,
                q.to,
                q.app.as_deref(),
                q.provider.as_deref(),
                q.model.as_deref(),
            )
            .map_err(|e| e.to_string())
            .and_then(|v| to_json(v).map(|d| json!({ "models": d })))
        })
        .await
    }

    async fn usage_providers(&self, q: UsageQuery) -> BackendResult<Value> {
        self.blocking(move |s| {
            s.db.get_provider_stats(
                q.from,
                q.to,
                q.app.as_deref(),
                q.provider.as_deref(),
                q.model.as_deref(),
            )
            .map_err(|e| e.to_string())
            .and_then(|v| to_json(v).map(|d| json!({ "providers": d })))
        })
        .await
    }

    async fn usage_logs(
        &self,
        q: UsageQuery,
        status: Option<u16>,
        page: u32,
        page_size: u32,
    ) -> BackendResult<Value> {
        self.blocking(move |s| {
            let filters = crate::services::usage_stats::LogFilters {
                app_type: q.app,
                provider_name: q.provider,
                model: q.model,
                status_code: status,
                start_date: q.from,
                end_date: q.to,
            };
            s.db.get_request_logs(&filters, page, page_size)
                .map_err(|e| e.to_string())
                .and_then(to_json)
                .map(|mut v| {
                    if let Some(items) = v["data"].as_array_mut() {
                        for it in items {
                            strip_log_internals(it);
                        }
                    }
                    v
                })
        })
        .await
    }

    async fn usage_log(&self, request_id: &str) -> BackendResult<Value> {
        let id = request_id.to_string();
        self.blocking(move |s| {
            let detail = s.db.get_request_detail(&id).map_err(|e| e.to_string())?;
            let mut v = to_json(detail)?;
            strip_log_internals(&mut v);
            Ok(v)
        })
        .await
    }

    async fn usage_first_date(&self, q: UsageQuery) -> BackendResult<Value> {
        self.blocking(move |s| {
            let day = s
                .db
                .get_first_usage_date(q.app.as_deref(), q.provider.as_deref(), q.model.as_deref())
                .map_err(|e| e.to_string())?;
            let ms = day
                .as_deref()
                .and_then(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
                .and_then(|d| d.and_hms_opt(0, 0, 0))
                .and_then(|dt| dt.and_local_timezone(chrono::Local).earliest())
                .map(|t| t.timestamp_millis());
            Ok(json!({ "firstDateMs": ms, "firstDate": day }))
        })
        .await
    }

    async fn usage_last_sync(&self) -> BackendResult<Value> {
        let at = crate::services::session_usage::last_sync_completed_at();
        // Stored in seconds or ms depending on the upstream version: normalise to ms.
        let ms = at.map(|t| if t < 100_000_000_000 { t * 1000 } else { t });
        Ok(json!({ "lastSyncMs": ms }))
    }

    async fn usage_sessions(&self, q: UsageQuery) -> BackendResult<Value> {
        self.blocking(move |s| {
            let conn = crate::database::lock_recovering(&s.db.conn).map_err(|e| e.to_string())?;
            // Detail logs only: the daily rollups of older logs carry no session id. Same proxy /
            // session-log de-duplication as every other usage query.
            let dedup = crate::services::usage_stats::effective_usage_log_filter_for_range(
                &conn, "l", q.from, q.to,
            )
            .map_err(|e| e.to_string())?;
            let app_clause = if q.app.is_some() {
                " AND l.app_type = ?3"
            } else {
                ""
            };
            let sql = format!(
                "SELECT l.app_type, NULLIF(l.session_id, ''), COUNT(*),
                    COALESCE(SUM(CAST(l.total_cost_usd AS REAL)), 0),
                    COALESCE(SUM(l.input_tokens), 0), COALESCE(SUM(l.output_tokens), 0),
                    COALESCE(SUM(l.cache_read_tokens), 0), COALESCE(SUM(l.cache_creation_tokens), 0),
                    MAX(l.created_at)
                 FROM proxy_request_logs l
                 WHERE ({dedup}) AND l.created_at >= ?1 AND l.created_at <= ?2{app_clause}
                 GROUP BY l.app_type, NULLIF(l.session_id, '')"
            );
            let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
            let from = q.from.unwrap_or(0);
            let to = q.to.unwrap_or(i64::MAX / 2);
            let map_row = |r: &rusqlite::Row<'_>| {
                Ok(json!({
                    "app": r.get::<_, String>(0)?,
                    "sessionId": r.get::<_, Option<String>>(1)?,
                    "requests": r.get::<_, i64>(2)?,
                    "costUsd": r.get::<_, f64>(3)?,
                    "inputTokens": r.get::<_, i64>(4)?,
                    "outputTokens": r.get::<_, i64>(5)?,
                    "cacheReadTokens": r.get::<_, i64>(6)?,
                    "cacheCreationTokens": r.get::<_, i64>(7)?,
                    "lastMs": r.get::<_, Option<i64>>(8)?.map(|t| t.saturating_mul(1000)),
                }))
            };
            let rows = if let Some(app) = q.app.as_deref() {
                stmt.query_map(rusqlite::params![from, to, app], map_row)
                    .map_err(|e| e.to_string())?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| e.to_string())?
            } else {
                stmt.query_map(rusqlite::params![from, to], map_row)
                    .map_err(|e| e.to_string())?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| e.to_string())?
            };
            Ok(Value::Array(rows))
        })
        .await
    }

    async fn usage_hours(&self, q: UsageQuery) -> BackendResult<Value> {
        self.blocking(move |s| {
            let conn = crate::database::lock_recovering(&s.db.conn).map_err(|e| e.to_string())?;
            usage_hour_rows(&conn, &q).map(Value::Array)
        })
        .await
    }

    async fn quota(&self, tool: &str) -> BackendResult<Value> {
        // Same routing as the desktop's `get_subscription_quota` command: Antigravity reads its
        // signed-in account's quota directly (falling back to the CLI path inside `agy_quota`);
        // the CLI path is only used when the account manager is not available.
        let q = match self.app.try_state::<crate::commands::AgyAccountState>() {
            Some(agy) if tool == "agy" => {
                crate::commands::agy_quota(
                    &agy.0,
                    None,
                    // Remote polling shares the desktop's short-lived quota cache.
                    std::time::Duration::from_secs(20),
                    false,
                )
                .await?
            }
            _ => crate::services::subscription::get_subscription_quota(tool).await?,
        };
        to_json(q)
    }

    async fn mcp_servers(&self) -> BackendResult<Value> {
        self.blocking(|s| {
            let servers = McpService::get_all_servers(&s).map_err(|e| e.to_string())?;
            Ok(json!({ "servers": servers.values().collect::<Vec<_>>() }))
        })
        .await
    }

    async fn mcp_toggle(&self, id: &str, app: &str, enabled: bool) -> BackendResult<Value> {
        let app_type = parse_app(app)?;
        let id = id.to_string();
        let r = self
            .blocking(move |s| {
                McpService::toggle_app(&s, &id, app_type, enabled).map_err(|e| e.to_string())?;
                Ok(json!({ "ok": true }))
            })
            .await;
        let _ = self.app.emit("mcp-changed", json!({ "source": "remote" }));
        r
    }

    async fn skills(&self) -> BackendResult<Value> {
        self.blocking(|s| {
            SkillService::get_all_installed(&s.db)
                .map_err(|e| e.to_string())
                .and_then(|v| to_json(v).map(|sk| json!({ "skills": sk })))
        })
        .await
    }

    async fn skill_toggle(&self, id: &str, app: &str, enabled: bool) -> BackendResult<Value> {
        let app_type = parse_app(app)?;
        let id = id.to_string();
        self.blocking(move |s| {
            SkillService::toggle_app(&s.db, &id, &app_type, enabled).map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        })
        .await
    }

    async fn prompts(&self, app: &str) -> BackendResult<Value> {
        let app_type = parse_app(app)?;
        self.blocking(move |s| {
            let p = PromptService::get_prompts(&s, app_type).map_err(|e| e.to_string())?;
            Ok(json!({ "prompts": p.values().collect::<Vec<_>>() }))
        })
        .await
    }

    async fn prompt_enable(&self, app: &str, id: &str) -> BackendResult<Value> {
        let app_type = parse_app(app)?;
        let id = id.to_string();
        self.blocking(move |s| {
            PromptService::enable_prompt(&s, app_type, &id).map_err(|e| e.to_string())?;
            Ok(json!({ "ok": true }))
        })
        .await
    }

    async fn settings(&self) -> BackendResult<Value> {
        let s = crate::settings::get_settings_for_frontend();
        let v = to_json(s)?;
        // Whitelist: only display-relevant, non-sensitive settings.
        let keys = [
            "language",
            "theme",
            "minimizeToTrayOnClose",
            "launchOnStartup",
            "silentStartup",
            "claudeConfigDir",
            "codexConfigDir",
            "geminiConfigDir",
            "quotaDisplay",
            // Currency, exchange rates and digits used to show costs (the phone mirrors them).
            "usageDisplay",
            "visibleApps",
        ];
        let mut out = serde_json::Map::new();
        for k in keys {
            if let Some(x) = v.get(k) {
                out.insert(k.to_string(), x.clone());
            }
        }
        Ok(Value::Object(out))
    }

    async fn proxy_status(&self) -> BackendResult<Value> {
        let state = self.state()?;
        let status = state.proxy_service.get_status().await?;
        to_json(status)
    }

    async fn health(&self) -> BackendResult<Value> {
        let state = self.state()?;
        let running = state.proxy_service.is_running().await;
        Ok(json!({
            "database": "ok",
            "proxyRunning": running,
            "dataDir": "~/.switchtether",
        }))
    }

    async fn session_index(&self) -> BackendResult<Vec<IndexedSession>> {
        tokio::task::spawn_blocking(|| {
            crate::session_manager::scan_sessions()
                .into_iter()
                .map(|m| IndexedSession {
                    provider_id: m.provider_id,
                    session_id: m.session_id,
                    title: m.title,
                    summary: m.summary,
                    project_dir: m.project_dir,
                    created_at_ms: m.created_at,
                    last_active_at_ms: m.last_active_at,
                    source_path: m.source_path,
                    resume_command: m.resume_command,
                })
                .collect()
        })
        .await
        .map_err(|e| e.to_string())
    }

    async fn session_messages(&self, provider_id: &str, source_path: &str) -> BackendResult<Value> {
        let (p, s) = (provider_id.to_string(), source_path.to_string());
        tokio::task::spawn_blocking(move || {
            // In tray/lightweight mode the desktop's 96 MiB TranscriptCache is disabled to keep
            // idle RAM down; keep a small 2-entry / 16 MiB cache here so phones browsing sessions
            // while the desktop sits in the tray do not re-parse the same file on every request.
            let transcript = if crate::lightweight::is_lightweight_mode() {
                static REMOTE_CACHE: std::sync::LazyLock<
                    crate::session_manager::cache::TranscriptCache,
                > = std::sync::LazyLock::new(|| {
                    crate::session_manager::cache::TranscriptCache::new(2, 16 * 1024 * 1024)
                });
                let source = crate::session_manager::content::validate_source(&p, &s)?;
                let fp = crate::session_manager::cache::source_fingerprint(&source)
                    .map_err(|e| format!("Failed to read session source: {e}"))?;
                let key = (source.provider_id.clone(), source.raw.clone());
                let (t, _) = REMOTE_CACHE.get_or_load(key, fp, || {
                    crate::session_manager::load_messages(&source.provider_id, &source.load_path())
                        .map(crate::session_manager::cache::Transcript::new)
                })?;
                t
            } else {
                crate::session_manager::load_transcript(&p, &s)?.transcript
            };
            let msgs: Vec<Value> = transcript
                .messages
                .iter()
                .map(|m| json!({ "role": m.role, "content": m.content, "ts": m.ts }))
                .collect();
            Ok(Value::Array(msgs))
        })
        .await
        .map_err(|e| e.to_string())?
    }

    async fn agent_models(&self, agent: &str) -> BackendResult<Value> {
        match agent {
            // The signed-in agy's own list, read the way the desktop's provider form does
            // (`agy models`; no key, no settings written). Ids are agy's display names, which
            // are also what its settings store.
            "agy" => {
                let models = crate::commands::get_agy_models(None, None).await?;
                Ok(Value::Array(
                    models
                        .into_iter()
                        .map(|m| json!({ "id": m.id, "displayName": m.id }))
                        .collect(),
                ))
            }
            _ => Ok(Value::Null),
        }
    }
}

/// Requests of the request log per desktop-local hour of the day (`GET /v1/stats/remote`
/// `agentHours`): `[{ hour, requests, totalTokens, costUsd }]`, hours without requests left out.
/// Detail logs only: the daily rollups of older logs carry no time of day. Same proxy /
/// session-log de-duplication as every other usage query; SQLite's `localtime` is the desktop
/// time zone, like the days of the statistics.
fn usage_hour_rows(conn: &rusqlite::Connection, q: &UsageQuery) -> Result<Vec<Value>, String> {
    let dedup =
        crate::services::usage_stats::effective_usage_log_filter_for_range(conn, "l", q.from, q.to)
            .map_err(|e| e.to_string())?;
    let app_clause = if q.app.is_some() {
        " AND l.app_type = ?3"
    } else {
        ""
    };
    let sql = format!(
        "SELECT CAST(strftime('%H', l.created_at, 'unixepoch', 'localtime') AS INTEGER),
            COUNT(*),
            COALESCE(SUM(l.input_tokens + l.output_tokens + l.cache_read_tokens
                + l.cache_creation_tokens), 0),
            COALESCE(SUM(CAST(l.total_cost_usd AS REAL)), 0)
         FROM proxy_request_logs l
         WHERE ({dedup}) AND l.created_at >= ?1 AND l.created_at <= ?2{app_clause}
         GROUP BY 1"
    );
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let from = q.from.unwrap_or(0);
    let to = q.to.unwrap_or(i64::MAX / 2);
    let map_row = |r: &rusqlite::Row<'_>| {
        Ok(json!({
            "hour": r.get::<_, Option<i64>>(0)?.unwrap_or(0),
            "requests": r.get::<_, i64>(1)?,
            "totalTokens": r.get::<_, i64>(2)?,
            "costUsd": r.get::<_, f64>(3)?,
        }))
    };
    let rows = if let Some(app) = q.app.as_deref() {
        stmt.query_map(rusqlite::params![from, to, app], map_row)
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?
    } else {
        stmt.query_map(rusqlite::params![from, to], map_row)
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?
    };
    Ok(rows)
}

/// Fields of a request log entry that phones don't need.
fn strip_log_internals(v: &mut Value) {
    if let Some(o) = v.as_object_mut() {
        for k in ["providerId", "costMultiplier", "pricingModel"] {
            o.remove(k);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_fields_are_pointers_with_hints() {
        let cfg = json!({
            "env": { "ANTHROPIC_AUTH_TOKEN": "sk-ant-0123456789abcdefWXYZ", "ANTHROPIC_BASE_URL": "https://x" },
            "auth": { "OPENAI_API_KEY": "" }
        });
        let f = secret_fields(&cfg);
        let tok = f
            .iter()
            .find(|x| x["field"] == "/env/ANTHROPIC_AUTH_TOKEN")
            .unwrap();
        assert_eq!(tok["configured"], true);
        assert_eq!(tok["hint"], "…WXYZ");
        let oai = f
            .iter()
            .find(|x| x["field"] == "/auth/OPENAI_API_KEY")
            .unwrap();
        assert_eq!(oai["configured"], false);
        assert!(!f.iter().any(|x| x["field"] == "/env/ANTHROPIC_BASE_URL"));
        let view = provider_view(
            &serde_json::from_value(json!({"id":"p","name":"P","settingsConfig": cfg})).unwrap(),
            "p",
        );
        assert!(!view.to_string().contains("0123456789abcdef"));
        assert_eq!(view["isCurrent"], true);
    }

    #[test]
    fn usage_hours_group_requests_by_desktop_local_hour() {
        use chrono::TimeZone;
        let db = crate::database::Database::memory().unwrap();
        let at = |h: u32, m: u32| {
            chrono::Local
                .with_ymd_and_hms(2026, 11, 20, h, m, 0)
                .earliest()
                .unwrap()
                .timestamp()
        };
        {
            let conn = crate::database::lock_recovering(&db.conn).unwrap();
            for (i, ts) in [at(21, 10), at(21, 50), at(9, 5)].into_iter().enumerate() {
                conn.execute(
                    "INSERT INTO proxy_request_logs (request_id, provider_id, app_type, model,
                        input_tokens, output_tokens, total_cost_usd, latency_ms, status_code, created_at)
                     VALUES (?1, 'p', 'claude', 'm', 10, 5, '0.5', 1, 200, ?2)",
                    rusqlite::params![format!("r{i}"), ts],
                )
                .unwrap();
            }
        }
        let conn = crate::database::lock_recovering(&db.conn).unwrap();
        let q = UsageQuery {
            from: Some(at(0, 0)),
            to: Some(at(23, 59)),
            ..Default::default()
        };
        let rows = usage_hour_rows(&conn, &q).unwrap();
        let hour = |h: i64| rows.iter().find(|r| r["hour"] == h).cloned();
        assert_eq!(hour(21).unwrap()["requests"], 2);
        assert_eq!(hour(21).unwrap()["totalTokens"], 30);
        assert_eq!(hour(9).unwrap()["requests"], 1);
        assert!(hour(10).is_none());
    }
}

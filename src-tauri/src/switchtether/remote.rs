//! Desktop lifecycle of the Remote Core: configuration, start/stop, pairing
//! QR codes, device management, event forwarding to the desktop UI and the
//! quit flow.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use switchtether_core::agents::claude::ClaudeObserver;
use switchtether_core::agents::AgentHub;
use switchtether_core::api::ApiContext;
use switchtether_core::events::EventBus;
use switchtether_core::identity::ServerIdentity;
use switchtether_core::net::{candidate_hosts, NetworkMode};
use switchtether_core::registry::Registry;
use switchtether_core::secret_store::SecretBackendKind;
use switchtether_core::terminal::TerminalManager;
use switchtether_core::{RemoteServer, RemoteServerConfig, RemoteServerHandle};
use tauri::Emitter;
use tokio_util::sync::CancellationToken;

pub const UI_EVENT: &str = "switchtether-remote-event";
const RELAY_TOKEN_SECRET: &str = "relay-token";
const RELAY_KEY_SECRET: &str = "relay-key";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RemoteConfig {
    /// On by default for new installs (no `config.json` yet). A saved `false` is
    /// kept: the server stays off once the user turns it off.
    pub enabled: bool,
    pub port: u16,
    pub network_mode: NetworkMode,
    pub server_name: Option<String>,
    /// Optional relay (docs/RELAY.md): off unless the user turns it on.
    pub relay_enabled: bool,
    /// `tcp://host:port` or `wss://host/v1/tunnel`
    pub relay_url: Option<String>,
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            port: switchtether_core::DEFAULT_PORT,
            network_mode: NetworkMode::Lan,
            server_name: None,
            relay_enabled: false,
            relay_url: None,
        }
    }
}

pub fn remote_dir() -> PathBuf {
    // Device-local (not affected by the configurable/synced config dir).
    crate::config::get_app_home_dir().join("remote")
}

fn config_path() -> PathBuf {
    remote_dir().join("config.json")
}

fn load_config() -> RemoteConfig {
    parse_config(std::fs::read_to_string(config_path()).ok().as_deref())
}

/// No file: defaults (server on). A file that cannot be read as a config keeps the
/// server off rather than turning it on behind a choice the user may have saved.
fn parse_config(text: Option<&str>) -> RemoteConfig {
    match text {
        None => RemoteConfig::default(),
        Some(s) => serde_json::from_str(s).unwrap_or(RemoteConfig {
            enabled: false,
            ..RemoteConfig::default()
        }),
    }
}

fn save_config(c: &RemoteConfig) -> Result<(), String> {
    std::fs::create_dir_all(remote_dir()).map_err(|e| e.to_string())?;
    let s = serde_json::to_string_pretty(c).map_err(|e| e.to_string())?;
    crate::config::atomic_write_private(&config_path(), s.as_bytes()).map_err(|e| e.to_string())
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "Desktop".into())
}

fn server_id(dir: &std::path::Path) -> String {
    let p = dir.join("server-id");
    if let Ok(s) = std::fs::read_to_string(&p) {
        let s = s.trim().to_string();
        if !s.is_empty() {
            return s;
        }
    }
    let id = switchtether_core::util::new_id();
    let _ = std::fs::write(&p, &id);
    id
}

fn relay_config_from(
    c: &RemoteConfig,
    store: &dyn switchtether_core::secret_store::SecretStore,
) -> Option<switchtether_core::relay::RelayConfig> {
    if !c.relay_enabled {
        return None;
    }
    let url = c.relay_url.clone().filter(|u| !u.trim().is_empty())?;
    let token = match store.get(RELAY_TOKEN_SECRET) {
        Ok(Some(t)) if !t.is_empty() => t,
        _ => {
            let t = switchtether_core::util::random_token();
            store.set(RELAY_TOKEN_SECRET, &t).ok()?;
            t
        }
    };
    let key = store
        .get(RELAY_KEY_SECRET)
        .ok()
        .flatten()
        .filter(|k| !k.is_empty())?;
    Some(switchtether_core::relay::RelayConfig {
        url: url.trim().to_string(),
        token,
        key,
    })
}

pub struct RemoteRuntime {
    pub ctx: Arc<ApiContext>,
    pub secret_backend: SecretBackendKind,
    pub identity_created: bool,
    secret_store: Arc<dyn switchtether_core::secret_store::SecretStore>,
    relay_key_set: AtomicBool,
    hosts_cache: Mutex<Option<(Instant, NetworkMode, Vec<Value>)>>,
    config: Mutex<RemoteConfig>,
    handle: tokio::sync::Mutex<Option<RemoteServerHandle>>,
    last_error: Mutex<Option<String>>,
    cancel: CancellationToken,
    /// Loopback endpoint for switchtether-shim (takeover hooks).
    attach: Mutex<Option<switchtether_core::attach::AttachBroker>>,
}

impl RemoteRuntime {
    pub async fn init(app: tauri::AppHandle) -> anyhow::Result<Arc<Self>> {
        let dir = remote_dir();
        let (config, sid, store, identity, created, backend_kind, registry, has_relay_key) = {
            let dir = dir.clone();
            tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                std::fs::create_dir_all(&dir)?;
                let config = load_config();
                let sid = server_id(&dir);
                let store: Arc<dyn switchtether_core::secret_store::SecretStore> =
                    Arc::from(switchtether_core::secret_store::default_store(&dir));
                let kind = store.kind();
                let (identity, created) =
                    ServerIdentity::load_or_create(&dir, store.as_ref(), "SwitchTether Desktop")?;
                let has_relay_key = store
                    .get(RELAY_KEY_SECRET)
                    .ok()
                    .flatten()
                    .is_some_and(|k| !k.is_empty());
                let registry = Registry::open(&dir.join("remote.db"))?;
                Ok((
                    config,
                    sid,
                    store,
                    identity,
                    created,
                    kind,
                    registry,
                    has_relay_key,
                ))
            })
            .await??
        };
        let bus = EventBus::new(10_000);
        let backend = Arc::new(super::bridge::CcSwitchBridge::new(app.clone()));
        let hub = AgentHub::new(bus.clone(), backend.clone(), ClaudeObserver::detect());
        let terminals = TerminalManager::new(bus.clone(), Some(dir.join("terminal-logs")));
        let ctx = ApiContext::new(
            RemoteServerConfig {
                data_dir: dir.clone(),
                port: config.port,
                network_mode: config.network_mode,
                server_name: config.server_name.clone().unwrap_or_else(hostname),
                server_version: app.package_info().version.to_string(),
                relay: None,
            },
            sid,
            identity,
            registry,
            bus.clone(),
            backend,
            terminals,
            hub.clone(),
        );
        let cancel = CancellationToken::new();
        hub.start_tailer(cancel.clone());
        let attach = match switchtether_core::attach::AttachBroker::start(
            hub.clone(),
            ctx.terminals.clone(),
            dir.join("attach.json"),
            cancel.child_token(),
        )
        .await
        {
            Ok(b) => Some(b),
            Err(e) => {
                log::warn!("[switchtether] attach broker unavailable: {e}");
                None
            }
        };

        // Forward selected events to the desktop UI.
        let mut rx = bus.subscribe();
        let app2 = app.clone();
        let c2 = cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = c2.cancelled() => break,
                    ev = rx.recv() => match ev {
                        Ok(ev) => {
                            if matches!(ev.topic.as_str(),
                                "device.paired" | "device.revoked" | "terminal.created" | "terminal.exited"
                                | "session.upserted" | "approval.resolved" | "provider.switched") {
                                let _ = app2.emit(UI_EVENT, json!({ "topic": ev.topic, "data": ev.data }));
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(_) => break,
                    }
                }
            }
        });

        let rt = Arc::new(Self {
            ctx,
            secret_backend: backend_kind,
            identity_created: created,
            secret_store: store,
            relay_key_set: AtomicBool::new(has_relay_key),
            hosts_cache: Mutex::new(None),
            config: Mutex::new(config.clone()),
            handle: tokio::sync::Mutex::new(None),
            last_error: Mutex::new(None),
            cancel,
            attach: Mutex::new(attach),
        });
        if config.enabled {
            if let Err(e) = rt.start().await {
                log::warn!("[switchtether] remote server failed to start: {e}");
            }
        }
        // Development aid (debug builds only): log a pairing link so automated
        // smoke tests can pair without clicking through the UI.
        #[cfg(debug_assertions)]
        if std::env::var_os("SWITCHTETHER_DEV_LOG_PAIRING").is_some() {
            match rt.create_pairing().await {
                Ok(v) => log::info!(
                    "[switchtether][dev] pairing link: {}",
                    v["uri"].as_str().unwrap_or("")
                ),
                Err(e) => log::warn!("[switchtether][dev] pairing link unavailable: {e}"),
            }
        }
        Ok(rt)
    }

    pub async fn start(&self) -> Result<(), String> {
        let mut h = self.handle.lock().await;
        if h.is_some() {
            return Ok(());
        }
        let c = self.config.lock().clone();
        let relay = if c.relay_enabled {
            let store = self.secret_store.clone();
            let c2 = c.clone();
            tokio::task::spawn_blocking(move || relay_config_from(&c2, store.as_ref()))
                .await
                .map_err(|e| e.to_string())?
        } else {
            None
        };
        {
            let mut cfg = self.ctx.config.write();
            cfg.port = c.port;
            cfg.network_mode = c.network_mode;
            cfg.server_name = c.server_name.clone().unwrap_or_else(hostname);
            cfg.relay = relay;
        }
        match RemoteServer::start(self.ctx.clone()).await {
            Ok(handle) => {
                *h = Some(handle);
                *self.last_error.lock() = None;
                Ok(())
            }
            Err(e) => {
                let msg = e.to_string();
                *self.last_error.lock() = Some(msg.clone());
                Err(msg)
            }
        }
    }

    pub async fn stop(&self) {
        if let Some(h) = self.handle.lock().await.take() {
            self.ctx.pairing.cancel_all();
            h.shutdown().await;
        }
    }

    pub async fn running_port(&self) -> Option<u16> {
        self.handle.lock().await.as_ref().map(|h| h.port())
    }

    pub async fn set_config(&self, mut new: RemoteConfig) -> Result<Value, String> {
        if new.port < 1024 {
            return Err("port must be >= 1024".into());
        }
        if let Some(n) = &new.server_name {
            let trimmed: String = n.trim().chars().take(64).collect();
            new.server_name = (!trimmed.is_empty()).then_some(trimmed);
        }
        let old = self.config.lock().clone();
        if new.relay_enabled {
            let url = new.relay_url.clone().unwrap_or_default();
            switchtether_core::relay::parse_url(&url).map_err(|e| e.to_string())?;
            if !self.relay_key_set.load(Ordering::Relaxed) {
                return Err("set the relay key first".into());
            }
        }
        let to_save = new.clone();
        tokio::task::spawn_blocking(move || save_config(&to_save))
            .await
            .map_err(|e| e.to_string())??;
        *self.config.lock() = new.clone();
        let restart = old.port != new.port
            || old.network_mode != new.network_mode
            || old.relay_enabled != new.relay_enabled
            || old.relay_url != new.relay_url;
        if !new.enabled {
            self.stop().await;
        } else if restart || self.running_port().await.is_none() {
            self.stop().await;
            self.start().await?;
        }
        if let Some(name) = &new.server_name {
            self.ctx.config.write().server_name = name.clone();
        }
        Ok(self.status().await)
    }

    /// Store (or clear with an empty string) the relay key; restarts the relay link.
    pub async fn set_relay_key(&self, key: String) -> Result<Value, String> {
        let key = key.trim().to_string();
        if !key.is_empty() {
            switchtether_core::relay::decode_key(&key).map_err(|e| e.to_string())?;
        }
        let store = self.secret_store.clone();
        let is_set = !key.is_empty();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            if key.is_empty() {
                let _ = store.delete(RELAY_KEY_SECRET);
            } else {
                store
                    .set(RELAY_KEY_SECRET, &key)
                    .map_err(|e| e.to_string())?;
            }
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())??;
        self.relay_key_set.store(is_set, Ordering::Relaxed);
        if self.running_port().await.is_some() {
            self.stop().await;
            self.start().await?;
        }
        Ok(self.status().await)
    }

    /// New relay token: phones must re-pair (or fetch it again while connected).
    pub async fn reset_relay_token(&self) -> Result<Value, String> {
        let store = self.secret_store.clone();
        tokio::task::spawn_blocking(move || {
            store
                .set(RELAY_TOKEN_SECRET, &switchtether_core::util::random_token())
                .map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())??;
        if self.running_port().await.is_some() {
            self.stop().await;
            self.start().await?;
        }
        Ok(self.status().await)
    }

    async fn cached_hosts(&self, mode: NetworkMode) -> Vec<Value> {
        if let Some((at, m, hosts)) = self.hosts_cache.lock().as_ref() {
            if *m == mode && at.elapsed() < Duration::from_secs(10) {
                return hosts.clone();
            }
        }
        let hosts: Vec<Value> = tokio::task::spawn_blocking(move || {
            candidate_hosts(mode)
                .into_iter()
                .map(|h| json!(h))
                .collect()
        })
        .await
        .unwrap_or_default();
        *self.hosts_cache.lock() = Some((Instant::now(), mode, hosts.clone()));
        hosts
    }

    pub async fn status(&self) -> Value {
        let cfg = self.config.lock().clone();
        let port = self.running_port().await;
        let hosts = self.cached_hosts(cfg.network_mode).await;
        json!({
            "config": cfg,
            "running": port.is_some(),
            "port": port,
            "error": self.last_error.lock().clone(),
            "fingerprint": self.ctx.identity.fingerprint,
            "fingerprintDisplay": switchtether_core::util::format_fingerprint(&self.ctx.identity.fingerprint),
            "serverName": self.ctx.config.read().server_name,
            "secretBackend": self.secret_backend,
            "identityCreatedThisLaunch": self.identity_created,
            "hosts": hosts,
            "connections": self.ctx.connections.list(&self.ctx.registry),
            "pairedDevices": self.ctx.registry.active_device_count(),
            "terminals": self.ctx.terminals.count(),
            "managedSessions": self.ctx.agents.managed_count(),
            "relay": self.ctx.relay_status.lock().clone(),
            "relayKeySet": self.relay_key_set.load(Ordering::Relaxed),
        })
    }

    pub async fn create_pairing(&self) -> Result<Value, String> {
        let Some(port) = self.running_port().await else {
            return Err("enable the remote server first".into());
        };
        let mode = self.config.lock().network_mode;
        let hosts: Vec<String> = candidate_hosts(mode)
            .into_iter()
            .map(|h| h.address)
            .collect();
        if hosts.is_empty() {
            return Err(
                "no usable network address found (connect to Wi-Fi/LAN or Tailscale)".into(),
            );
        }
        let name = self.ctx.config.read().server_name.clone();
        let mut offer = self
            .ctx
            .pairing
            .create(hosts, port, &self.ctx.identity.fingerprint, &name);
        if let Some(relay) = self.ctx.config.read().relay.clone() {
            offer.uri = switchtether_core::pairing::with_relay(&offer.uri, &relay);
        }
        let svg =
            qrcode::QrCode::with_error_correction_level(offer.uri.as_bytes(), qrcode::EcLevel::M)
                .map_err(|e| e.to_string())?
                .render::<qrcode::render::svg::Color>()
                .min_dimensions(260, 260)
                .quiet_zone(true)
                .build();
        Ok(json!({
            "pairingId": offer.pairing_id,
            "code": offer.code,
            "uri": offer.uri,
            "expiresAt": offer.expires_at,
            "qrSvg": svg,
            "hosts": offer.hosts,
            "port": offer.port,
            "fingerprintDisplay": switchtether_core::util::format_fingerprint(&offer.server_fingerprint),
        }))
    }

    /// What would be interrupted by quitting SwitchTether.
    pub async fn quit_impact(&self) -> Value {
        let terminals: Vec<Value> = self
            .ctx
            .terminals
            .list()
            .into_iter()
            .filter(|t| !t.exited)
            .map(|t| json!({ "id": t.id, "title": t.title, "shell": t.shell, "cwd": t.cwd }))
            .collect();
        json!({
            "terminals": terminals,
            "connections": self.ctx.connections.len(),
            "managedSessions": self.ctx.agents.managed_count(),
        })
    }

    /// Called when SwitchTether really exits: end PTYs and managed agent
    /// processes it owns, close connections. Externally started Claude Code /
    /// Codex processes are never touched.
    pub async fn shutdown_for_exit(&self) {
        let n = self.ctx.terminals.kill_all();
        self.ctx.agents.shutdown();
        // Only a `dsh web` SwitchTether started for the phone; one the user started is untouched.
        self.ctx.dsh_web.shutdown();
        self.ctx
            .events
            .publish("server.shutdown", json!({ "reason": "desktop_exit" }));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        self.stop().await;
        self.attach.lock().take();
        self.cancel.cancel();
        log::info!("[switchtether] remote shutdown: ended {n} terminal(s)");
    }
}

/// Managed state holder; filled asynchronously after startup.
#[derive(Default)]
pub struct RemoteState(pub tokio::sync::OnceCell<Arc<RemoteRuntime>>);

impl RemoteState {
    pub fn get(&self) -> Result<Arc<RemoteRuntime>, String> {
        self.0
            .get()
            .cloned()
            .ok_or_else(|| "remote service is still initialising".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_is_on_for_new_installs_and_a_saved_choice_is_kept() {
        assert!(parse_config(None).enabled, "new install: on by default");
        let off = serde_json::to_string(&RemoteConfig {
            enabled: false,
            ..RemoteConfig::default()
        })
        .unwrap();
        assert!(!parse_config(Some(&off)).enabled, "saved off stays off");
        assert!(
            !parse_config(Some("not json")).enabled,
            "unreadable file: off"
        );
        assert!(parse_config(Some(r#"{"enabled":true}"#)).enabled);
    }
}

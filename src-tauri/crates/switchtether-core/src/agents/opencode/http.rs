//! A minimal HTTP/1.1 client for an `opencode serve` on the loopback interface: JSON requests
//! and the server-sent event stream (`GET /event`). Every request carries the server's Basic
//! credentials (`OPENCODE_SERVER_PASSWORD`, user `opencode`).

use std::time::Duration;

use base64::Engine as _;
use futures::StreamExt;
use http_body_util::{BodyExt, BodyStream, Full};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::sync::mpsc;

use crate::error::{ApiError, ApiResult};

#[derive(Clone)]
pub struct OcClient {
    pub port: u16,
    auth: String,
    /// `directory` query value: the folder the server answers for.
    directory: Option<String>,
}

fn enc(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC).to_string()
}

impl OcClient {
    pub fn new(port: u16, user: &str, password: &str, directory: Option<String>) -> Self {
        let token = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
        Self {
            port,
            auth: format!("Basic {token}"),
            directory,
        }
    }

    fn uri(&self, path: &str) -> String {
        match &self.directory {
            Some(d) => {
                let sep = if path.contains('?') { '&' } else { '?' };
                format!("{path}{sep}directory={}", enc(d))
            }
            None => path.to_string(),
        }
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<hyper::Response<hyper::body::Incoming>, String> {
        let tcp = TcpStream::connect(("127.0.0.1", self.port))
            .await
            .map_err(|e| format!("connect: {e}"))?;
        let _ = tcp.set_nodelay(true);
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp))
            .await
            .map_err(|e| e.to_string())?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let bytes = body
            .map(|b| serde_json::to_vec(b).unwrap_or_default())
            .unwrap_or_default();
        let req = hyper::Request::builder()
            .method(method)
            .uri(self.uri(path))
            .header("host", format!("127.0.0.1:{}", self.port))
            .header("authorization", &self.auth)
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .body(Full::new(axum::body::Bytes::from(bytes)))
            .map_err(|e| e.to_string())?;
        sender.send_request(req).await.map_err(|e| e.to_string())
    }

    /// A JSON request; `Null` for an empty answer. Non-2xx answers are errors carrying
    /// OpenCode's message.
    pub async fn call(&self, method: &str, path: &str, body: Option<&Value>) -> ApiResult<Value> {
        self.call_with_timeout(method, path, body, Duration::from_secs(30))
            .await
    }

    pub async fn call_with_timeout(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> ApiResult<Value> {
        let run = async {
            let resp = self.send(method, path, body).await?;
            let status = resp.status();
            let bytes = resp
                .into_body()
                .collect()
                .await
                .map_err(|e| e.to_string())?
                .to_bytes();
            Ok::<_, String>((status, bytes))
        };
        let (status, bytes) = tokio::time::timeout(timeout, run)
            .await
            .map_err(|_| ApiError::internal("opencode", format!("{method} {path} timed out")))?
            .map_err(|e| ApiError::internal("opencode", format!("{method} {path}: {e}")))?;
        let v: Value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
        };
        if status.is_success() {
            return Ok(v);
        }
        let msg = v
            .pointer("/data/message")
            .or_else(|| v.get("message"))
            .or_else(|| v.pointer("/error/message"))
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_else(|| v.to_string());
        let msg = crate::redact::redact_text(&msg);
        Err(match status.as_u16() {
            400 | 422 => ApiError::validation(format!("OpenCode: {msg}")),
            404 => ApiError::not_found(format!("OpenCode: {msg}")),
            409 => ApiError::conflict(format!("OpenCode: {msg}")),
            _ => {
                log::warn!("[opencode] {method} {path} → {status}: {msg}");
                ApiError::backend(format!("OpenCode: {msg}"))
            }
        })
    }

    /// The server's event stream: one JSON value per `data:` line, until the stream ends or the
    /// receiver is dropped.
    pub async fn events(&self, path: &str) -> Result<mpsc::Receiver<Value>, String> {
        let resp = self.send("GET", path, None).await?;
        if !resp.status().is_success() {
            return Err(format!("event stream: {}", resp.status()));
        }
        let (tx, rx) = mpsc::channel(1024);
        tokio::spawn(async move {
            let mut body = BodyStream::new(resp.into_body());
            let mut buf: Vec<u8> = Vec::new();
            while let Some(frame) = body.next().await {
                let Ok(frame) = frame else { break };
                let Ok(data) = frame.into_data() else {
                    continue;
                };
                buf.extend_from_slice(&data);
                while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = buf.drain(..=nl).collect();
                    let line = String::from_utf8_lossy(&line);
                    let line = line.trim_end_matches(['\r', '\n']);
                    if let Some(payload) = line.strip_prefix("data:") {
                        if let Ok(v) = serde_json::from_str::<Value>(payload.trim_start()) {
                            if tx.send(v).await.is_err() {
                                return;
                            }
                        }
                    }
                }
                if buf.len() > 64 * 1024 * 1024 {
                    buf.clear();
                }
            }
        });
        Ok(rx)
    }
}

/// `opencode serve` prints `opencode server listening on http://127.0.0.1:<port>` once it is up.
pub fn parse_listening_line(line: &str) -> Option<u16> {
    let rest = line.split("listening on http://").nth(1)?;
    let hostport = rest.split(['/', ' ']).next()?;
    hostport.rsplit(':').next()?.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listening_line_gives_the_port() {
        assert_eq!(
            parse_listening_line("opencode server listening on http://127.0.0.1:47123"),
            Some(47123)
        );
        assert_eq!(
            parse_listening_line("opencode server listening on http://127.0.0.1:5000/ (ready)"),
            Some(5000)
        );
        assert_eq!(parse_listening_line("Warning: something"), None);
    }

    #[test]
    fn directory_is_passed_as_a_query_parameter() {
        let c = OcClient::new(1, "opencode", "pw", Some("C:\\a b".into()));
        assert_eq!(c.uri("/session"), "/session?directory=C%3A%5Ca%20b");
        assert_eq!(c.uri("/find?x=1"), "/find?x=1&directory=C%3A%5Ca%20b");
    }
}

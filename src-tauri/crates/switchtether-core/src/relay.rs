//! Desktop side of the optional SwitchTether relay (docs/RELAY.md).
//!
//! The desktop keeps one authenticated control connection to the relay. When a
//! phone asks for it, the desktop checks the relay access token, opens a data
//! connection and hands the byte stream to the normal TLS server — the phone's
//! mutual-TLS session runs end-to-end through the relay, unchanged.

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use futures::{ready, Sink, Stream};
use parking_lot::Mutex;
use serde::Serialize;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt,
};
use tokio_util::sync::CancellationToken;

use crate::identity::ServerIdentity;

pub const PROTOCOL: &str = "ST-RELAY/1";
const MAX_LINE: usize = 8 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Silence on the control connection for this long means the link is dead. The relay pings every
/// 30 s and the desktop every [CONTROL_PING] (answered with `PONG`), so a healthy link is never
/// quiet this long; a link that died without a FIN (network switch, sleep, NAT) is noticed within
/// it instead of after the relay's 90 s, and phones stop getting `ERR offline` that much sooner.
const CONTROL_IDLE: Duration = Duration::from_secs(45);
/// How often the desktop pings the relay on its control connection (RELAY.md §2.1: both directions).
const CONTROL_PING: Duration = Duration::from_secs(20);
/// Longest wait between control reconnect attempts. The desktop is plugged in and phones wait
/// for it: a relay restart must not leave it away for a minute.
const CONTROL_MAX_BACKOFF: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayConfig {
    /// `tcp://host:port` or `ws(s)://host/v1/tunnel`
    pub url: String,
    /// Access token phones must present (from the pairing link).
    pub token: String,
    /// Relay key from the relay operator (base64url, 32 bytes): proves to the
    /// relay that this desktop may use it (docs/RELAY.md §2.0).
    pub key: String,
}

/// Decode and check a relay key (base64url without padding, 32 bytes).
pub fn decode_key(key: &str) -> anyhow::Result<Vec<u8>> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(key.trim().trim_end_matches('='))
        .map_err(|_| anyhow::anyhow!("relay key is not valid base64url"))?;
    anyhow::ensure!(bytes.len() == 32, "relay key must be 32 bytes");
    Ok(bytes)
}

/// Relay-key MAC (docs/RELAY.md §2.0).
pub fn key_mac(key: &[u8], role: &str, nonce: &str, fp: &str) -> String {
    let k = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    let tag = ring::hmac::sign(
        &k,
        format!("switchtether-relay-v1 {role}\n{nonce}\n{fp}").as_bytes(),
    );
    b64(tag.as_ref())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayUrl {
    Tcp { host: String, port: u16 },
    Ws(String),
}

pub fn parse_url(url: &str) -> anyhow::Result<RelayUrl> {
    let url = url.trim();
    if let Some(rest) = url.strip_prefix("tcp://") {
        let rest = rest.trim_end_matches('/');
        let (host, port) = match rest.rsplit_once(':') {
            // `[v6]` without a port
            Some(_) if rest.ends_with(']') => (rest, 47700),
            Some((h, p)) => (h, p.parse::<u16>()?),
            None => (rest, 47700),
        };
        anyhow::ensure!(!host.is_empty(), "relay host missing");
        let host = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        return Ok(RelayUrl::Tcp { host, port });
    }
    if url.starts_with("wss://") || url.starts_with("ws://") {
        let after = url.split_once("://").map(|(_, r)| r).unwrap_or("");
        let host = after.split(['/', '?']).next().unwrap_or("");
        anyhow::ensure!(!host.is_empty(), "relay host missing");
        return Ok(RelayUrl::Ws(url.to_string()));
    }
    anyhow::bail!("relay URL must start with tcp://, wss:// or ws://")
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayStatus {
    /// `off`, `connecting`, `connected`, `error`
    pub state: String,
    pub error: Option<String>,
    pub tunnels: u64,
}

pub trait ByteStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> ByteStream for T {}
pub type BoxStream = Pin<Box<dyn ByteStream>>;

/// Called with each accepted tunnel (raw TLS bytes from a phone).
pub type OnTunnel = Arc<dyn Fn(BoxStream, SocketAddr) + Send + Sync>;

/// Shared rustls client config for outbound `wss://` relay connections.
///
/// Reusing one `ClientConfig` avoids rebuilding the root store on every tunnel
/// accept and enables rustls's in-memory session cache for outer TLS resumption.
fn ws_tls_config() -> Arc<rustls::ClientConfig> {
    static CFG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CFG.get_or_init(|| {
        let roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let mut cfg = rustls::ClientConfig::builder_with_provider(crate::tls::provider())
            .with_safe_default_protocol_versions()
            .expect("ring supports the default TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Arc::new(cfg)
    })
    .clone()
}

async fn open(url: &RelayUrl) -> anyhow::Result<(BoxStream, SocketAddr)> {
    match url {
        RelayUrl::Tcp { host, port } => {
            let s = tokio::time::timeout(
                HANDSHAKE_TIMEOUT,
                tokio::net::TcpStream::connect((host.as_str(), *port)),
            )
            .await??;
            crate::server::configure_tcp_stream(&s, Duration::from_secs(30));
            let addr = s.peer_addr()?;
            Ok((Box::pin(s), addr))
        }
        RelayUrl::Ws(u) => {
            let connector = tokio_tungstenite::Connector::Rustls(ws_tls_config());
            let (ws, _) = tokio::time::timeout(
                HANDSHAKE_TIMEOUT,
                tokio_tungstenite::connect_async_tls_with_config(
                    u.as_str(),
                    None,
                    true,
                    Some(connector),
                ),
            )
            .await??;
            let addr = match ws.get_ref() {
                tokio_tungstenite::MaybeTlsStream::Plain(s) => {
                    crate::server::configure_tcp_stream(s, Duration::from_secs(30));
                    s.peer_addr().ok()
                }
                tokio_tungstenite::MaybeTlsStream::Rustls(s) => {
                    let tcp = s.get_ref().0;
                    crate::server::configure_tcp_stream(tcp, Duration::from_secs(30));
                    tcp.peer_addr().ok()
                }
                _ => None,
            }
            .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 0)));
            Ok((Box::pin(ws_bridge(ws)), addr))
        }
    }
}

/// Expose a WebSocket (binary messages) directly as an [`AsyncRead`] + [`AsyncWrite`] byte stream
/// without intermediate duplex buffers or bridge tasks.
struct WsByteStream<S> {
    ws: tokio_tungstenite::WebSocketStream<S>,
    read_buf: Vec<u8>,
    read_pos: usize,
    read_eof: bool,
}

impl<S> WsByteStream<S> {
    fn new(ws: tokio_tungstenite::WebSocketStream<S>) -> Self {
        Self {
            ws,
            read_buf: Vec::new(),
            read_pos: 0,
            read_eof: false,
        }
    }
}

impl<S> AsyncRead for WsByteStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        use tokio_tungstenite::tungstenite::Message;
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if self.read_pos < self.read_buf.len() {
            let avail = &self.read_buf[self.read_pos..];
            let n = avail.len().min(buf.remaining());
            buf.put_slice(&avail[..n]);
            self.read_pos += n;
            if self.read_pos >= self.read_buf.len() {
                self.read_buf.clear();
                self.read_pos = 0;
            }
            return Poll::Ready(Ok(()));
        }
        if self.read_eof {
            return Poll::Ready(Ok(()));
        }
        loop {
            match Pin::new(&mut self.ws).poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) | Poll::Ready(Some(Ok(Message::Close(_)))) => {
                    self.read_eof = true;
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Some(Ok(Message::Binary(b)))) => {
                    if b.is_empty() {
                        continue;
                    }
                    let n = b.len().min(buf.remaining());
                    buf.put_slice(&b[..n]);
                    if n < b.len() {
                        self.read_buf = b;
                        self.read_pos = n;
                    }
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Some(Ok(_))) => continue,
                Poll::Ready(Some(Err(e))) => {
                    self.read_eof = true;
                    return Poll::Ready(Err(std::io::Error::other(e)));
                }
            }
        }
    }
}

impl<S> AsyncWrite for WsByteStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        use tokio_tungstenite::tungstenite::Message;
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        ready!(Pin::new(&mut self.ws).poll_ready(cx)).map_err(std::io::Error::other)?;
        // Keep binary frames well within the 64 KiB relay protocol cap (docs/RELAY.md §1).
        let n = buf.len().min(32 * 1024);
        Pin::new(&mut self.ws)
            .start_send(Message::Binary(buf[..n].to_vec()))
            .map_err(std::io::Error::other)?;
        Poll::Ready(Ok(n))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.ws)
            .poll_flush(cx)
            .map_err(std::io::Error::other)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.ws)
            .poll_close(cx)
            .map_err(std::io::Error::other)
    }
}

fn ws_bridge<S>(ws: tokio_tungstenite::WebSocketStream<S>) -> WsByteStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    WsByteStream::new(ws)
}

/// Read one `\n`-terminated line from a buffered control stream (never used where raw bytes follow).
async fn read_line_buffered<S: AsyncBufRead + Unpin + ?Sized>(s: &mut S) -> anyhow::Result<String> {
    let mut out = Vec::with_capacity(64);
    let mut limited = s.take((MAX_LINE + 1) as u64);
    let n = limited.read_until(b'\n', &mut out).await?;
    anyhow::ensure!(n > 0, "relay closed the connection");
    if out.last() != Some(&b'\n') {
        anyhow::ensure!(out.len() <= MAX_LINE, "relay line too long");
        anyhow::bail!("relay closed the connection");
    }
    out.pop(); // '\n'
    if out.last() == Some(&b'\r') {
        out.pop();
    }
    anyhow::ensure!(out.len() <= MAX_LINE, "relay line too long");
    Ok(String::from_utf8(out)?)
}

/// Read one `\n`-terminated line without reading past it (raw bytes follow).
async fn read_line<S: AsyncRead + Unpin + ?Sized>(s: &mut S) -> anyhow::Result<String> {
    let mut out = Vec::with_capacity(64);
    let mut b = [0u8; 1];
    loop {
        let n = s.read(&mut b).await?;
        anyhow::ensure!(n == 1, "relay closed the connection");
        if b[0] == b'\n' {
            break;
        }
        out.push(b[0]);
        anyhow::ensure!(out.len() <= MAX_LINE, "relay line too long");
    }
    if out.last() == Some(&b'\r') {
        out.pop();
    }
    Ok(String::from_utf8(out)?)
}

async fn write_line<S: AsyncWrite + Unpin + ?Sized>(s: &mut S, line: &str) -> anyhow::Result<()> {
    s.write_all(format!("{line}\n").as_bytes()).await?;
    s.flush().await?;
    Ok(())
}

fn expect_ok(line: &str) -> anyhow::Result<()> {
    if line == "OK" {
        return Ok(());
    }
    match line.strip_prefix("ERR ") {
        Some(e) => anyhow::bail!("relay refused: {e}"),
        None => anyhow::bail!("unexpected relay reply: {line}"),
    }
}

/// Message signed to prove ownership of `fp` (docs/RELAY.md §2.1).
pub fn auth_message(nonce: &str, fp: &str) -> Vec<u8> {
    format!("switchtether-relay-v1\n{nonce}\n{fp}").into_bytes()
}

fn b64(data: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
}

async fn control_session(
    url: &RelayUrl,
    cfg: &RelayConfig,
    identity: &ServerIdentity,
    status: &Mutex<RelayStatus>,
    on_tunnel: &OnTunnel,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    let (s, _) = open(url).await?;
    control_on(s, url, cfg, identity, status, on_tunnel, cancel).await
}

/// The control protocol on an open connection to the relay (handshake, then the line loop).
async fn control_on(
    mut s: BoxStream,
    url: &RelayUrl,
    cfg: &RelayConfig,
    identity: &ServerIdentity,
    status: &Mutex<RelayStatus>,
    on_tunnel: &OnTunnel,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    let fp = &identity.fingerprint;
    tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        write_line(&mut s, &format!("{PROTOCOL} LISTEN {fp}")).await?;
        let line = read_line(&mut s).await?;
        let nonce = line
            .strip_prefix("CHALLENGE ")
            .ok_or_else(|| anyhow::anyhow!("unexpected relay reply: {line}"))?;
        let sig = identity.sign(&auth_message(nonce, fp))?;
        write_line(
            &mut s,
            &format!(
                "AUTH {} {} {}",
                b64(&identity.cert_der),
                b64(&sig),
                key_mac(&decode_key(&cfg.key)?, "listen", nonce, fp)
            ),
        )
        .await?;
        expect_ok(&read_line(&mut s).await?)
    })
    .await??;
    {
        let mut st = status.lock();
        st.state = "connected".into();
        st.error = None;
    }
    log::info!("[relay] connected to {}", cfg.url);
    // Lines are read by their own task: `read_line_buffered` is not cancel-safe, and the loop
    // below also wakes for its own pings. Control connections only ever carry lines, so buffering
    // avoids one-byte syscalls per character.
    let (rd, mut s) = tokio::io::split(s);
    let mut rd = tokio::io::BufReader::with_capacity(4096, rd);
    let (line_tx, mut lines) = tokio::sync::mpsc::channel::<anyhow::Result<String>>(16);
    let reader = tokio::spawn(async move {
        loop {
            let l = read_line_buffered(&mut rd).await;
            let end = l.is_err();
            if line_tx.send(l).await.is_err() || end {
                break;
            }
        }
    });
    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _reader = AbortOnDrop(reader);
    let mut ping =
        tokio::time::interval_at(tokio::time::Instant::now() + CONTROL_PING, CONTROL_PING);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_rx = tokio::time::Instant::now();
    loop {
        let line = tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            _ = ping.tick() => {
                anyhow::ensure!(last_rx.elapsed() < CONTROL_IDLE, "relay control connection silent for {}s", CONTROL_IDLE.as_secs());
                write_line(&mut s, "PING").await?;
                continue;
            }
            l = lines.recv() => match l {
                Some(l) => l?,
                None => anyhow::bail!("relay closed the connection"),
            },
        };
        last_rx = tokio::time::Instant::now();
        let mut parts = line.split(' ');
        match parts.next() {
            Some("PING") => write_line(&mut s, "PONG").await?,
            Some("PONG") => {}
            Some("INCOMING") => {
                let (Some(conn), Some(token)) = (parts.next(), parts.next()) else {
                    continue;
                };
                if !crate::util::ct_eq(token, &cfg.token) {
                    log::info!("[relay] rejected a tunnel with a wrong access token");
                    write_line(&mut s, &format!("REJECT {conn}")).await?;
                    continue;
                }
                let (url, fp, conn) = (url.clone(), fp.clone(), conn.to_string());
                let on_tunnel = on_tunnel.clone();
                tokio::spawn(async move {
                    match accept(&url, &fp, &conn).await {
                        Ok((stream, addr)) => on_tunnel(stream, addr),
                        Err(e) => log::warn!("[relay] could not accept a tunnel: {e}"),
                    }
                });
                status.lock().tunnels += 1;
            }
            _ => log::debug!("[relay] ignored control line"),
        }
    }
}

async fn accept(url: &RelayUrl, fp: &str, conn: &str) -> anyhow::Result<(BoxStream, SocketAddr)> {
    let (mut s, addr) = open(url).await?;
    tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        write_line(&mut s, &format!("{PROTOCOL} ACCEPT {fp} {conn}")).await?;
        expect_ok(&read_line(&mut s).await?)
    })
    .await??;
    Ok((s, addr))
}

/// Keep a control connection to the relay until `cancel`, reconnecting with
/// backoff. Status is kept in `status` for the settings page.
pub fn spawn(
    cfg: RelayConfig,
    identity: ServerIdentity,
    status: Arc<Mutex<RelayStatus>>,
    on_tunnel: OnTunnel,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        let url = match parse_url(&cfg.url) {
            Ok(u) => u,
            Err(e) => {
                *status.lock() = RelayStatus {
                    state: "error".into(),
                    error: Some(e.to_string()),
                    tunnels: 0,
                };
                return;
            }
        };
        let mut backoff = Duration::from_secs(1);
        loop {
            status.lock().state = "connecting".into();
            let res = control_session(&url, &cfg, &identity, &status, &on_tunnel, &cancel).await;
            if cancel.is_cancelled() {
                break;
            }
            let connected_before = status.lock().state == "connected";
            if let Err(e) = res {
                log::warn!("[relay] {e}");
                let mut st = status.lock();
                st.state = "error".into();
                st.error = Some(e.to_string());
            }
            if connected_before {
                backoff = Duration::from_secs(1);
            }
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(CONTROL_MAX_BACKOFF);
        }
        status.lock().state = "off".into();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        assert_eq!(
            parse_url("tcp://relay.example.com:4000").unwrap(),
            RelayUrl::Tcp {
                host: "relay.example.com".into(),
                port: 4000
            }
        );
        assert_eq!(
            parse_url("tcp://relay.example.com").unwrap(),
            RelayUrl::Tcp {
                host: "relay.example.com".into(),
                port: 47700
            }
        );
        assert_eq!(
            parse_url("tcp://[::1]:9").unwrap(),
            RelayUrl::Tcp {
                host: "::1".into(),
                port: 9
            }
        );
        assert!(matches!(
            parse_url("wss://r.example/v1/tunnel").unwrap(),
            RelayUrl::Ws(_)
        ));
        assert!(parse_url("http://x").is_err());
        assert!(parse_url("tcp://:80").is_err());
    }

    #[test]
    fn relay_keys_and_macs() {
        assert!(decode_key("short").is_err());
        let key = b64(&[7u8; 32]);
        let raw = decode_key(&key).unwrap();
        assert_eq!(raw.len(), 32);
        let a = key_mac(&raw, "connect", "bm9uY2U", "ab");
        assert_eq!(a, key_mac(&raw, "connect", "bm9uY2U", "ab"));
        assert_ne!(a, key_mac(&raw, "listen", "bm9uY2U", "ab"));
        assert_ne!(a, key_mac(&raw, "connect", "other", "ab"));
    }

    /// Same MACs as the Go relay (protocol/fixtures/relay/relay_key_vector.json, mirrored in the
    /// SwitchTether-Relay repository under internal/relay/testdata).
    #[test]
    fn relay_key_mac_matches_the_go_relay_vector() {
        let v: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../protocol/fixtures/relay/relay_key_vector.json"
        ))
        .unwrap();
        let key = decode_key(v["key"].as_str().unwrap()).unwrap();
        for c in v["cases"].as_array().unwrap() {
            assert_eq!(
                key_mac(
                    &key,
                    c["role"].as_str().unwrap(),
                    v["nonce"].as_str().unwrap(),
                    v["fp"].as_str().unwrap()
                ),
                c["mac"].as_str().unwrap()
            );
        }
    }

    #[test]
    fn signature_verifies_with_the_certificate_key() {
        let id = ServerIdentity::generate("t").unwrap();
        let msg = auth_message("bm9uY2U", &id.fingerprint);
        let sig = id.sign(&msg).unwrap();
        // Verify with the public key from the certificate (what the relay does).
        let (_, cert) = x509_parser_lite(&id.cert_der);
        let pk =
            ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_ASN1, cert);
        pk.verify(&msg, &sig).unwrap();
    }

    /// A relay that answers the desktop's first ping and then goes silent without closing (a link
    /// that died without a FIN): the desktop pings on its own and gives up within the idle limit.
    #[tokio::test(start_paused = true)]
    async fn control_link_is_pinged_and_dropped_when_silent() {
        use tokio::io::AsyncBufReadExt;
        let (desktop_end, relay_end) = tokio::io::duplex(4096);
        let relay = tokio::spawn(async move {
            let (rd, mut wr) = tokio::io::split(relay_end);
            let mut lines = tokio::io::BufReader::new(rd).lines();
            assert!(lines
                .next_line()
                .await
                .unwrap()
                .unwrap()
                .contains(" LISTEN "));
            wr.write_all(
                b"CHALLENGE bm9uY2U
",
            )
            .await
            .unwrap();
            assert!(lines
                .next_line()
                .await
                .unwrap()
                .unwrap()
                .starts_with("AUTH "));
            wr.write_all(
                b"OK
",
            )
            .await
            .unwrap();
            let mut pings = 0;
            while let Ok(Some(l)) = lines.next_line().await {
                if l == "PING" {
                    pings += 1;
                    if pings == 1 {
                        wr.write_all(
                            b"PONG
",
                        )
                        .await
                        .unwrap();
                    }
                }
            }
            pings
        });
        let cfg = RelayConfig {
            url: "tcp://127.0.0.1:9".into(),
            token: "t".into(),
            key: b64(&[7u8; 32]),
        };
        let identity = ServerIdentity::generate("t").unwrap();
        let status = Mutex::new(RelayStatus::default());
        let on_tunnel: OnTunnel = Arc::new(|_, _| {});
        let cancel = CancellationToken::new();
        let started = tokio::time::Instant::now();
        let err = control_on(
            Box::pin(desktop_end),
            &parse_url(&cfg.url).unwrap(),
            &cfg,
            &identity,
            &status,
            &on_tunnel,
            &cancel,
        )
        .await
        .unwrap_err();
        let took = started.elapsed();
        assert!(err.to_string().contains("silent"), "{err}");
        assert_eq!(status.lock().state, "connected");
        assert!(
            took >= CONTROL_IDLE && took <= CONTROL_IDLE + CONTROL_PING * 2,
            "{took:?}"
        );
        drop(err);
        // The desktop pinged more than once before giving up.
        let pings = tokio::time::timeout(Duration::from_secs(5), relay)
            .await
            .unwrap()
            .unwrap();
        assert!(pings >= 2, "{pings}");
    }

    #[test]
    fn ws_tls_config_is_reused_for_session_resumption() {
        let a = ws_tls_config();
        let b = ws_tls_config();
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(a.alpn_protocols, vec![b"http/1.1".to_vec()]);
    }

    /// Extract the uncompressed P-256 point from a certificate (test helper):
    /// the SubjectPublicKeyInfo bit string is the only `04 || X || Y` run of 65 bytes
    /// preceded by `03 42 00`.
    fn x509_parser_lite(der: &[u8]) -> ((), Vec<u8>) {
        let pos = der
            .windows(4)
            .position(|w| w == [0x03, 0x42, 0x00, 0x04])
            .expect("p-256 key");
        ((), der[pos + 3..pos + 3 + 65].to_vec())
    }
}

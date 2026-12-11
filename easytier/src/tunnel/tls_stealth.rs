use std::{
    io,
    net::SocketAddr,
    path::Path,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use easytier_core::{
    socket::tcp::{VirtualTcpSocket, VirtualTcpSplit},
    tunnel::{Tunnel, TunnelError, tcp::TcpTunnelUpgrader},
};
use hmac::{Hmac, Mac as _};
use rand::{Rng as _, RngCore as _};
use rustls::pki_types::ServerName;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::{
    proto::common::TunnelInfo,
    tunnel::{
        build_url_from_socket_addr,
        stealth_tls::{
            build_tls13_client_config, build_tls13_server_config, resolve_client_sni,
            resolve_server_sni,
        },
    },
};

type HmacSha256 = Hmac<Sha256>;

pub const TLS_STEALTH_SCHEME: &str = "tls-stealth";
pub const TLS_STEALTH_PORT_OFFSET: u16 = 4;
pub const TLS_STEALTH_DEFAULT_PORT: u16 = 11010 + TLS_STEALTH_PORT_OFFSET;
pub const TLS_STEALTH_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const TLS_STEALTH_CLIENT_AUTH_TIMEOUT: Duration = Duration::from_secs(8);
pub const TLS_STEALTH_SERVER_IDLE_MIN_MS: u64 = 10_000;
pub const TLS_STEALTH_SERVER_IDLE_MAX_MS: u64 = 15_000;
pub const TLS_STEALTH_PROBE_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
pub const TLS_STEALTH_MAX_PENDING_UPGRADES: usize = 64;

pub const EKM_LABEL: &[u8] = b"easytier-tls-stealth-v1";
pub const AUTH_MAGIC: &[u8; 4] = b"ETS\x01";
pub const NONCE_LEN: usize = 16;
pub const MAC_LEN: usize = 32;
pub const PAD_LEN_FIELD_LEN: usize = 2;
pub const MAX_AUTH_PADDING_LEN: usize = 128;
pub const FIXED_AUTH_HEADER_LEN: usize = AUTH_MAGIC.len() + NONCE_LEN + MAC_LEN + PAD_LEN_FIELD_LEN; // 54 bytes

pub const ALPN_H2: &[u8] = b"h2";
pub const ALPN_HTTP11: &[u8] = b"http/1.1";
pub const DECOY_404_BODY: &[u8] = b"404 page not found\n";

const HTTP11_404_RESPONSE: &[u8] = b"HTTP/1.1 404 Not Found\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 19\r\nConnection: close\r\n\r\n404 page not found\n";
const HTTP11_408_RESPONSE: &[u8] =
    b"HTTP/1.1 408 Request Timeout\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

const H2_CLIENT_PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
/// RFC 9113 `SETTINGS` frame (`type=0x04, flags=0x00, stream=0`, `SETTINGS_MAX_CONCURRENT_STREAMS=100`).
const H2_SERVER_SETTINGS_FRAME: [u8; 15] = [
    0x00, 0x00, 0x06, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x64,
];
const H2_SETTINGS_ACK_FRAME: [u8; 9] = [0x00, 0x00, 0x00, 0x04, 0x01, 0x00, 0x00, 0x00, 0x00];
const H2_404_CONTENT_TYPE: &[u8] = b"text/plain; charset=utf-8";
const H2_MAX_FRAMES_TO_INSPECT: usize = 8;
const H2_MAX_INSPECT_BUF: usize = 32 * 1024;
const HTTP11_MAX_DRAIN_BYTES: usize = 4096;

pub struct TlsStealthStream<S> {
    inner: S,
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
}

impl<S> TlsStealthStream<S> {
    fn new(inner: S, local_addr: SocketAddr, peer_addr: SocketAddr) -> Self {
        Self {
            inner,
            local_addr,
            peer_addr,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for TlsStealthStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for TlsStealthStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

impl<S> VirtualTcpSocket for TlsStealthStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    fn into_split(self) -> VirtualTcpSplit {
        let (reader, writer) = tokio::io::split(self);
        (Box::new(reader), Box::new(writer))
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local_addr)
    }

    fn peer_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.peer_addr)
    }

    fn transport_label(&self) -> Option<&str> {
        Some(TLS_STEALTH_SCHEME)
    }
}

pub fn derive_tls_stealth_auth_key(network_name: &str, network_secret: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"easytier-tls-stealth-auth-v1:");
    hasher.update((network_name.len() as u32).to_be_bytes());
    hasher.update(network_name.as_bytes());
    hasher.update((network_secret.len() as u32).to_be_bytes());
    hasher.update(network_secret.as_bytes());
    hasher.finalize().into()
}

fn compute_client_mac(
    auth_key: &[u8; 32],
    ekm: &[u8; 32],
    client_nonce: &[u8; NONCE_LEN],
) -> [u8; MAC_LEN] {
    let mut mac = HmacSha256::new_from_slice(auth_key).expect("HMAC accepts 32-byte key");
    mac.update(b"client-auth-v1");
    mac.update(ekm);
    mac.update(client_nonce);
    mac.finalize().into_bytes().into()
}

fn verify_client_mac(
    auth_key: &[u8; 32],
    ekm: &[u8; 32],
    client_nonce: &[u8; NONCE_LEN],
    tag: &[u8],
) -> bool {
    let mut mac = HmacSha256::new_from_slice(auth_key).expect("HMAC accepts 32-byte key");
    mac.update(b"client-auth-v1");
    mac.update(ekm);
    mac.update(client_nonce);
    mac.verify_slice(tag).is_ok()
}

fn compute_server_mac(
    auth_key: &[u8; 32],
    ekm: &[u8; 32],
    client_nonce: &[u8; NONCE_LEN],
    server_nonce: &[u8; NONCE_LEN],
) -> [u8; MAC_LEN] {
    let mut mac = HmacSha256::new_from_slice(auth_key).expect("HMAC accepts 32-byte key");
    mac.update(b"server-auth-v1");
    mac.update(ekm);
    mac.update(client_nonce);
    mac.update(server_nonce);
    mac.finalize().into_bytes().into()
}

fn verify_server_mac(
    auth_key: &[u8; 32],
    ekm: &[u8; 32],
    client_nonce: &[u8; NONCE_LEN],
    server_nonce: &[u8; NONCE_LEN],
    tag: &[u8],
) -> bool {
    let mut mac = HmacSha256::new_from_slice(auth_key).expect("HMAC accepts 32-byte key");
    mac.update(b"server-auth-v1");
    mac.update(ekm);
    mac.update(client_nonce);
    mac.update(server_nonce);
    mac.verify_slice(tag).is_ok()
}

fn encode_auth_frame(nonce: &[u8; NONCE_LEN], mac: &[u8; MAC_LEN]) -> Vec<u8> {
    let mut rng = rand::thread_rng();
    let pad_len = rng.gen_range(0..=MAX_AUTH_PADDING_LEN);
    let mut frame = Vec::with_capacity(FIXED_AUTH_HEADER_LEN + pad_len);
    frame.extend_from_slice(AUTH_MAGIC);
    frame.extend_from_slice(nonce);
    frame.extend_from_slice(mac);
    frame.extend_from_slice(&(pad_len as u16).to_be_bytes());
    let pad_start = frame.len();
    frame.resize(pad_start + pad_len, 0);
    rng.fill_bytes(&mut frame[pad_start..]);
    frame
}

pub(crate) fn parse_client_alpn(url: &url::Url) -> Result<Vec<Vec<u8>>, TunnelError> {
    let mut selected: Option<Vec<Vec<u8>>> = None;
    for (k, v) in url.query_pairs() {
        if !k.eq_ignore_ascii_case("alpn") {
            continue;
        }
        let trimmed = v.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.eq_ignore_ascii_case("h2") {
            selected = Some(vec![ALPN_H2.to_vec()]);
        } else if trimmed.eq_ignore_ascii_case("http1.1")
            || trimmed.eq_ignore_ascii_case("http/1.1")
        {
            selected = Some(vec![ALPN_HTTP11.to_vec()]);
        } else {
            return Err(TunnelError::InvalidProtocol(format!(
                "unsupported tls-stealth alpn query value '{trimmed}'; expected h2 or http1.1"
            )));
        }
    }
    Ok(selected.unwrap_or_else(|| vec![ALPN_H2.to_vec(), ALPN_HTTP11.to_vec()]))
}

pub fn build_server_tls_config(
    stealth_sni: &str,
    cert_path: Option<&Path>,
    key_path: Option<&Path>,
) -> Result<Arc<rustls::ServerConfig>, TunnelError> {
    let config = build_tls13_server_config(
        stealth_sni,
        cert_path,
        key_path,
        vec![ALPN_H2.to_vec(), ALPN_HTTP11.to_vec()],
    )
    .map_err(|e| {
        TunnelError::ProtocolError(format!("tls-stealth server TLS config failed: {e}"))
    })?;
    Ok(Arc::new(config))
}

fn sample_server_idle_timeout() -> Duration {
    let ms = rand::thread_rng()
        .gen_range(TLS_STEALTH_SERVER_IDLE_MIN_MS..=TLS_STEALTH_SERVER_IDLE_MAX_MS);
    Duration::from_millis(ms)
}

fn append_h2_frame(out: &mut Vec<u8>, frame_type: u8, flags: u8, stream_id: u32, payload: &[u8]) {
    let len = payload.len();
    out.push(((len >> 16) & 0xff) as u8);
    out.push(((len >> 8) & 0xff) as u8);
    out.push((len & 0xff) as u8);
    out.push(frame_type);
    out.push(flags);
    out.extend_from_slice(&(stream_id & 0x7fff_ffff).to_be_bytes());
    out.extend_from_slice(payload);
}

fn build_h2_goaway_frame(last_stream_id: u32, error_code: u32) -> Vec<u8> {
    let mut payload = [0u8; 8];
    payload[..4].copy_from_slice(&(last_stream_id & 0x7fff_ffff).to_be_bytes());
    payload[4..].copy_from_slice(&error_code.to_be_bytes());
    let mut out = Vec::with_capacity(9 + 8);
    append_h2_frame(&mut out, 0x07, 0x00, 0, &payload);
    out
}

fn build_h2_404_response_frames(stream_id: u32) -> Vec<u8> {
    let mut hpack = Vec::with_capacity(4 + H2_404_CONTENT_TYPE.len());
    // RFC 7541 static table index 13: `:status: 404` -> 0x80 | 13 = 0x8d
    hpack.push(0x8d);
    // RFC 7541 §6.2.2 literal header without indexing (0000xxxx), static name index 31 (`content-type`):
    // 4-bit prefix 15 (0x0f), remainder 31 - 15 = 16 (0x10).
    hpack.extend_from_slice(&[0x0f, 0x10]);
    hpack.push(H2_404_CONTENT_TYPE.len() as u8);
    hpack.extend_from_slice(H2_404_CONTENT_TYPE);

    let mut out = Vec::with_capacity(9 + hpack.len() + 9 + DECOY_404_BODY.len() + 9 + 8);
    // HEADERS (type=0x01, flags=END_HEADERS 0x04)
    append_h2_frame(&mut out, 0x01, 0x04, stream_id, &hpack);
    // DATA (type=0x00, flags=END_STREAM 0x01)
    append_h2_frame(&mut out, 0x00, 0x01, stream_id, DECOY_404_BODY);
    // GOAWAY (type=0x07, NO_ERROR=0)
    out.extend_from_slice(&build_h2_goaway_frame(stream_id, 0));
    out
}

fn has_http_header_terminator(buf: &[u8]) -> bool {
    buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.windows(2).any(|w| w == b"\n\n")
}

async fn respond_http11_404_and_close<S>(
    stream: &mut tokio_rustls::server::TlsStream<S>,
    already_read: &[u8],
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if !already_read.is_empty()
        && !already_read.starts_with(AUTH_MAGIC)
        && !has_http_header_terminator(already_read)
        && already_read.len() < HTTP11_MAX_DRAIN_BYTES
    {
        let mut drained = already_read.to_vec();
        let deadline = tokio::time::Instant::now() + TLS_STEALTH_PROBE_DRAIN_TIMEOUT;
        let mut scratch = [0u8; 1024];
        while drained.len() < HTTP11_MAX_DRAIN_BYTES {
            let max_read = (HTTP11_MAX_DRAIN_BYTES - drained.len()).min(scratch.len());
            match tokio::time::timeout_at(deadline, stream.read(&mut scratch[..max_read])).await {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                Ok(Ok(n)) => {
                    drained.extend_from_slice(&scratch[..n]);
                    if has_http_header_terminator(&drained) {
                        break;
                    }
                }
            }
        }
    }

    let _ = stream.write_all(HTTP11_404_RESPONSE).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

async fn respond_http11_408_and_close<S>(stream: &mut tokio_rustls::server::TlsStream<S>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let _ = stream.write_all(HTTP11_408_RESPONSE).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

async fn fill_inspect_buffer<S>(
    stream: &mut tokio_rustls::server::TlsStream<S>,
    buf: &mut Vec<u8>,
    target_len: usize,
    deadline: tokio::time::Instant,
) -> bool
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if target_len > H2_MAX_INSPECT_BUF {
        return false;
    }
    let mut tmp = [0u8; 1024];
    while buf.len() < target_len {
        let want = (H2_MAX_INSPECT_BUF - buf.len()).min(tmp.len());
        if want == 0 {
            return false;
        }
        match tokio::time::timeout_at(deadline, stream.read(&mut tmp[..want])).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return false,
            Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
        }
    }
    true
}

async fn respond_h2_404_and_close<S>(
    stream: &mut tokio_rustls::server::TlsStream<S>,
    already_read: &[u8],
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if stream.write_all(&H2_SERVER_SETTINGS_FRAME).await.is_err() || stream.flush().await.is_err() {
        let _ = stream.shutdown().await;
        return;
    }

    let mut response_stream_id: u32 = 1;

    if !already_read.starts_with(AUTH_MAGIC) {
        let deadline = tokio::time::Instant::now() + TLS_STEALTH_PROBE_DRAIN_TIMEOUT;
        let mut buf = already_read.to_vec();

        if buf.len() < H2_CLIENT_PREFACE.len() && H2_CLIENT_PREFACE.starts_with(&buf) {
            let _ = fill_inspect_buffer(stream, &mut buf, H2_CLIENT_PREFACE.len(), deadline).await;
        }

        if buf.starts_with(H2_CLIENT_PREFACE) {
            let mut cursor = H2_CLIENT_PREFACE.len();
            for _ in 0..H2_MAX_FRAMES_TO_INSPECT {
                if !fill_inspect_buffer(stream, &mut buf, cursor + 9, deadline).await {
                    break;
                }
                let h = &buf[cursor..cursor + 9];
                let frame_len = ((h[0] as usize) << 16) | ((h[1] as usize) << 8) | (h[2] as usize);
                let frame_type = h[3];
                let flags = h[4];
                let stream_id = u32::from_be_bytes([h[5] & 0x7f, h[6], h[7], h[8]]);
                cursor += 9;

                if frame_len > 16_384 {
                    break;
                }
                if !fill_inspect_buffer(stream, &mut buf, cursor + frame_len, deadline).await {
                    break;
                }
                cursor += frame_len;

                if frame_type == 0x04
                    && (flags & 0x01) == 0
                    && (stream.write_all(&H2_SETTINGS_ACK_FRAME).await.is_err()
                        || stream.flush().await.is_err())
                {
                    break;
                } else if frame_type == 0x01 && stream_id != 0 {
                    response_stream_id = stream_id;
                    break;
                }
            }
        }
    }

    let frames = build_h2_404_response_frames(response_stream_id);
    let _ = stream.write_all(&frames).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

async fn respond_h2_timeout_and_close<S>(stream: &mut tokio_rustls::server::TlsStream<S>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut out = Vec::with_capacity(H2_SERVER_SETTINGS_FRAME.len() + 17);
    out.extend_from_slice(&H2_SERVER_SETTINGS_FRAME);
    out.extend_from_slice(&build_h2_goaway_frame(0, 0));
    let _ = stream.write_all(&out).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

async fn emit_decoy_404_and_close<S>(
    stream: &mut tokio_rustls::server::TlsStream<S>,
    alpn: Option<&[u8]>,
    already_read: &[u8],
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if alpn == Some(ALPN_H2) {
        respond_h2_404_and_close(stream, already_read).await;
    } else {
        respond_http11_404_and_close(stream, already_read).await;
    }
}

async fn emit_decoy_timeout_and_close<S>(
    stream: &mut tokio_rustls::server::TlsStream<S>,
    alpn: Option<&[u8]>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if alpn == Some(ALPN_H2) {
        respond_h2_timeout_and_close(stream).await;
    } else {
        respond_http11_408_and_close(stream).await;
    }
}

pub async fn upgrade_client<S>(
    socket: S,
    requested_url: url::Url,
    network_name: &str,
    network_secret: &str,
    flags_stealth_sni: &str,
) -> Result<Box<dyn Tunnel>, TunnelError>
where
    S: VirtualTcpSocket,
{
    let alpn_protocols = parse_client_alpn(&requested_url)?;
    let sni = resolve_client_sni(&requested_url, flags_stealth_sni, network_name);
    let server_name = ServerName::try_from(sni.clone()).map_err(|_| {
        TunnelError::InvalidProtocol(format!("invalid tls-stealth TLS SNI '{sni}'"))
    })?;

    let local_addr = socket.local_addr()?;
    let peer_addr = socket.peer_addr()?;

    let tls_config = build_tls13_client_config(alpn_protocols).map_err(|e| {
        TunnelError::ProtocolError(format!("tls-stealth client TLS config failed: {e}"))
    })?;
    let connector = TlsConnector::from(Arc::new(tls_config));
    let auth_key = derive_tls_stealth_auth_key(network_name, network_secret);

    let tls_stream = tokio::time::timeout(TLS_STEALTH_CLIENT_AUTH_TIMEOUT, async move {
        let mut tls_stream = connector.connect(server_name, socket).await.map_err(|e| {
            TunnelError::ProtocolError(format!("tls-stealth TLS 1.3 handshake failed: {e}"))
        })?;
        let ekm = tls_stream
            .get_ref()
            .1
            .export_keying_material([0u8; 32], EKM_LABEL, None)
            .map_err(|e| {
                TunnelError::ProtocolError(format!("tls-stealth TLS 1.3 EKM export failed: {e}"))
            })?;

        let mut client_nonce = [0u8; NONCE_LEN];
        rand::thread_rng().fill_bytes(&mut client_nonce);
        let client_mac = compute_client_mac(&auth_key, &ekm, &client_nonce);
        let auth_frame = encode_auth_frame(&client_nonce, &client_mac);

        tls_stream.write_all(&auth_frame).await.map_err(|e| {
            TunnelError::ProtocolError(format!("tls-stealth client auth write failed: {e}"))
        })?;
        tls_stream.flush().await.map_err(|e| {
            TunnelError::ProtocolError(format!("tls-stealth client auth flush failed: {e}"))
        })?;

        let mut reply_header = [0u8; FIXED_AUTH_HEADER_LEN];
        tls_stream
            .read_exact(&mut reply_header)
            .await
            .map_err(|e| {
                TunnelError::ProtocolError(format!("tls-stealth server auth read failed: {e}"))
            })?;

        if &reply_header[..AUTH_MAGIC.len()] != AUTH_MAGIC {
            return Err(TunnelError::ProtocolError(
                "tls-stealth server rejected auth or returned decoy".to_owned(),
            ));
        }

        let server_nonce: &[u8; NONCE_LEN] = reply_header
            [AUTH_MAGIC.len()..AUTH_MAGIC.len() + NONCE_LEN]
            .try_into()
            .expect("slice matches NONCE_LEN");
        let server_tag =
            &reply_header[AUTH_MAGIC.len() + NONCE_LEN..AUTH_MAGIC.len() + NONCE_LEN + MAC_LEN];
        let pad_len = u16::from_be_bytes([
            reply_header[FIXED_AUTH_HEADER_LEN - 2],
            reply_header[FIXED_AUTH_HEADER_LEN - 1],
        ]) as usize;

        if pad_len > MAX_AUTH_PADDING_LEN {
            return Err(TunnelError::ProtocolError(
                "tls-stealth server auth padding exceeds maximum bound".to_owned(),
            ));
        }

        if pad_len > 0 {
            let mut pad_buf = [0u8; MAX_AUTH_PADDING_LEN];
            tls_stream
                .read_exact(&mut pad_buf[..pad_len])
                .await
                .map_err(|e| {
                    TunnelError::ProtocolError(format!(
                        "tls-stealth server auth padding read failed: {e}"
                    ))
                })?;
        }

        if !verify_server_mac(&auth_key, &ekm, &client_nonce, server_nonce, server_tag) {
            return Err(TunnelError::ProtocolError(
                "tls-stealth server mutual HMAC verification failed".to_owned(),
            ));
        }

        Ok::<_, TunnelError>(tls_stream)
    })
    .await
    .map_err(TunnelError::Timeout)??;

    let info = TunnelInfo {
        tunnel_type: TLS_STEALTH_SCHEME.to_owned(),
        local_addr: Some(
            build_url_from_socket_addr(&local_addr.to_string(), TLS_STEALTH_SCHEME).into(),
        ),
        remote_addr: Some(requested_url.into()),
        resolved_remote_addr: Some(
            build_url_from_socket_addr(&peer_addr.to_string(), TLS_STEALTH_SCHEME).into(),
        ),
    };
    TcpTunnelUpgrader::new(info).upgrade(TlsStealthStream::new(tls_stream, local_addr, peer_addr))
}

enum ServerPreAuthRead {
    Complete { header: [u8; FIXED_AUTH_HEADER_LEN] },
    ProbeOrEof { already_read: Vec<u8> },
    TimedOut,
}

async fn read_server_auth_frame<S>(
    stream: &mut tokio_rustls::server::TlsStream<S>,
    deadline: tokio::time::Instant,
) -> ServerPreAuthRead
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut header = [0u8; FIXED_AUTH_HEADER_LEN];
    let mut filled = 0usize;

    while filled < FIXED_AUTH_HEADER_LEN {
        match tokio::time::timeout_at(deadline, stream.read(&mut header[filled..])).await {
            Err(_) => return ServerPreAuthRead::TimedOut,
            Ok(Ok(0)) | Ok(Err(_)) => {
                return ServerPreAuthRead::ProbeOrEof {
                    already_read: header[..filled].to_vec(),
                };
            }
            Ok(Ok(n)) => {
                filled += n;
                let checked = filled.min(AUTH_MAGIC.len());
                if header[..checked] != AUTH_MAGIC[..checked] {
                    return ServerPreAuthRead::ProbeOrEof {
                        already_read: header[..filled].to_vec(),
                    };
                }
            }
        }
    }

    let pad_len = u16::from_be_bytes([
        header[FIXED_AUTH_HEADER_LEN - 2],
        header[FIXED_AUTH_HEADER_LEN - 1],
    ]) as usize;
    if pad_len > MAX_AUTH_PADDING_LEN {
        return ServerPreAuthRead::ProbeOrEof {
            already_read: header.to_vec(),
        };
    }

    if pad_len > 0 {
        let mut pad_buf = [0u8; MAX_AUTH_PADDING_LEN];
        match tokio::time::timeout_at(deadline, stream.read_exact(&mut pad_buf[..pad_len])).await {
            Err(_) => return ServerPreAuthRead::TimedOut,
            Ok(Ok(_)) => {}
            Ok(Err(_)) => {
                return ServerPreAuthRead::ProbeOrEof {
                    already_read: header.to_vec(),
                };
            }
        }
    }

    ServerPreAuthRead::Complete { header }
}

pub async fn upgrade_server<S>(
    socket: S,
    local_url: url::Url,
    network_name: &str,
    network_secret: &str,
    stealth_sni: &str,
    cert_path: Option<&Path>,
    key_path: Option<&Path>,
) -> Result<Box<dyn Tunnel>, TunnelError>
where
    S: VirtualTcpSocket,
{
    let effective_sni = resolve_server_sni(stealth_sni, network_name);
    let server_config = build_server_tls_config(&effective_sni, cert_path, key_path)?;
    upgrade_server_with_config(
        socket,
        local_url,
        network_name,
        network_secret,
        server_config,
    )
    .await
}

pub async fn upgrade_server_with_config<S>(
    socket: S,
    local_url: url::Url,
    network_name: &str,
    network_secret: &str,
    server_config: Arc<rustls::ServerConfig>,
) -> Result<Box<dyn Tunnel>, TunnelError>
where
    S: VirtualTcpSocket,
{
    let local_addr = socket.local_addr()?;
    let peer_addr = socket.peer_addr()?;

    let idle_timeout = sample_server_idle_timeout();
    let deadline = tokio::time::Instant::now() + idle_timeout;

    let acceptor = TlsAcceptor::from(server_config);
    let mut tls_stream = tokio::time::timeout_at(deadline, acceptor.accept(socket))
        .await
        .map_err(TunnelError::Timeout)?
        .map_err(|e| TunnelError::ProtocolError(format!("tls-stealth TLS accept failed: {e}")))?;

    let negotiated_alpn = tls_stream.get_ref().1.alpn_protocol().map(|v| v.to_vec());
    let ekm = tls_stream
        .get_ref()
        .1
        .export_keying_material([0u8; 32], EKM_LABEL, None)
        .map_err(|e| {
            TunnelError::ProtocolError(format!("tls-stealth TLS 1.3 EKM export failed: {e}"))
        })?;

    let header = match read_server_auth_frame(&mut tls_stream, deadline).await {
        ServerPreAuthRead::Complete { header } => header,
        ServerPreAuthRead::ProbeOrEof { already_read } => {
            emit_decoy_404_and_close(&mut tls_stream, negotiated_alpn.as_deref(), &already_read)
                .await;
            return Err(TunnelError::InvalidPacket(
                "tls-stealth unauthorized probe served 404 decoy".to_owned(),
            ));
        }
        ServerPreAuthRead::TimedOut => {
            emit_decoy_timeout_and_close(&mut tls_stream, negotiated_alpn.as_deref()).await;
            return Err(TunnelError::InvalidPacket(
                "tls-stealth slow pre-auth probe closed cleanly".to_owned(),
            ));
        }
    };

    let client_nonce: &[u8; NONCE_LEN] = header[AUTH_MAGIC.len()..AUTH_MAGIC.len() + NONCE_LEN]
        .try_into()
        .expect("slice matches NONCE_LEN");
    let client_tag = &header[AUTH_MAGIC.len() + NONCE_LEN..AUTH_MAGIC.len() + NONCE_LEN + MAC_LEN];
    let auth_key = derive_tls_stealth_auth_key(network_name, network_secret);

    if !verify_client_mac(&auth_key, &ekm, client_nonce, client_tag) {
        emit_decoy_404_and_close(&mut tls_stream, negotiated_alpn.as_deref(), AUTH_MAGIC).await;
        return Err(TunnelError::InvalidPacket(
            "tls-stealth invalid network auth served 404 decoy".to_owned(),
        ));
    }

    let mut server_nonce = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut server_nonce);
    let server_mac = compute_server_mac(&auth_key, &ekm, client_nonce, &server_nonce);
    let reply_frame = encode_auth_frame(&server_nonce, &server_mac);

    tokio::time::timeout_at(deadline, async {
        tls_stream.write_all(&reply_frame).await.map_err(|e| {
            TunnelError::ProtocolError(format!("tls-stealth server auth write failed: {e}"))
        })?;
        tls_stream.flush().await.map_err(|e| {
            TunnelError::ProtocolError(format!("tls-stealth server auth flush failed: {e}"))
        })?;
        Ok::<_, TunnelError>(())
    })
    .await
    .map_err(TunnelError::Timeout)??;

    let remote_url = build_url_from_socket_addr(&peer_addr.to_string(), TLS_STEALTH_SCHEME);
    let info = TunnelInfo {
        tunnel_type: TLS_STEALTH_SCHEME.to_owned(),
        local_addr: Some(local_url.into()),
        remote_addr: Some(remote_url.clone().into()),
        resolved_remote_addr: Some(remote_url.into()),
    };
    TcpTunnelUpgrader::new(info).upgrade(TlsStealthStream::new(tls_stream, local_addr, peer_addr))
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use easytier_core::packet::ZCPacket;
    use futures::{SinkExt as _, StreamExt as _};
    use rcgen::generate_simple_self_signed;
    use rustls::pki_types::ServerName;
    use tempfile::NamedTempFile;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream, duplex};

    use super::*;
    use crate::{
        socket::tcp::RuntimeTcpSocket,
        tunnel::stealth_tls::{build_tls13_client_config, derive_auto_sni},
    };

    struct DuplexVirtualTcpSocket {
        inner: DuplexStream,
        local: SocketAddr,
        peer: SocketAddr,
    }

    impl AsyncRead for DuplexVirtualTcpSocket {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for DuplexVirtualTcpSocket {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    impl VirtualTcpSocket for DuplexVirtualTcpSocket {
        fn into_split(self) -> VirtualTcpSplit {
            let (reader, writer) = tokio::io::split(self);
            (Box::new(reader), Box::new(writer))
        }

        fn local_addr(&self) -> io::Result<SocketAddr> {
            Ok(self.local)
        }

        fn peer_addr(&self) -> io::Result<SocketAddr> {
            Ok(self.peer)
        }
    }

    fn duplex_pair() -> (DuplexVirtualTcpSocket, DuplexVirtualTcpSocket) {
        let (a, b) = duplex(64 * 1024);
        let client_addr: SocketAddr = "127.0.0.1:41001".parse().unwrap();
        let server_addr: SocketAddr = "127.0.0.1:11014".parse().unwrap();
        (
            DuplexVirtualTcpSocket {
                inner: a,
                local: client_addr,
                peer: server_addr,
            },
            DuplexVirtualTcpSocket {
                inner: b,
                local: server_addr,
                peer: client_addr,
            },
        )
    }

    fn assert_no_easytier_bytes(bytes: &[u8]) {
        assert!(
            !bytes.windows(4).any(|w| {
                w == AUTH_MAGIC
                    || w == b"ETQ1"
                    || w == 0xd1e1_a5e1u32.to_be_bytes()
                    || w == 0xd1e1_a5e1u32.to_le_bytes()
            }),
            "decoy response leaked EasyTier signature bytes: {bytes:?}"
        );
    }

    fn parse_h2_frames(bytes: &[u8]) -> Vec<(u8, u8, u32, Vec<u8>)> {
        let mut cursor = 0usize;
        let mut frames = Vec::new();
        while cursor < bytes.len() {
            assert!(
                cursor + 9 <= bytes.len(),
                "truncated HTTP/2 frame header at offset {cursor} in {} bytes",
                bytes.len()
            );
            let h = &bytes[cursor..cursor + 9];
            let len = ((h[0] as usize) << 16) | ((h[1] as usize) << 8) | (h[2] as usize);
            let frame_type = h[3];
            let flags = h[4];
            let stream_id = u32::from_be_bytes([h[5] & 0x7f, h[6], h[7], h[8]]);
            cursor += 9;
            assert!(
                cursor + len <= bytes.len(),
                "truncated HTTP/2 frame payload (need {len}, have {})",
                bytes.len() - cursor
            );
            let payload = bytes[cursor..cursor + len].to_vec();
            cursor += len;
            frames.push((frame_type, flags, stream_id, payload));
        }
        frames
    }

    fn assert_h2_404_sequence(bytes: &[u8], expected_stream_id: u32, expect_settings_ack: bool) {
        assert_no_easytier_bytes(bytes);
        let frames = parse_h2_frames(bytes);
        assert!(
            frames
                .iter()
                .any(|(t, f, s, _)| *t == 0x04 && (*f & 0x01) == 0 && *s == 0),
            "expected server SETTINGS frame, got {frames:?}"
        );
        if expect_settings_ack {
            assert!(
                frames.iter().any(|(t, f, s, p)| *t == 0x04
                    && (*f & 0x01) == 0x01
                    && *s == 0
                    && p.is_empty()),
                "expected server SETTINGS ACK frame, got {frames:?}"
            );
        }

        let headers = frames
            .iter()
            .find(|(t, _, s, _)| *t == 0x01 && *s == expected_stream_id)
            .expect("expected HEADERS frame on target stream");
        assert_ne!(headers.1 & 0x04, 0, "HEADERS must carry END_HEADERS");
        assert_eq!(headers.3[0], 0x8d, "HPACK must encode :status 404 (0x8d)");
        assert_eq!(
            &headers.3[1..3],
            &[0x0f, 0x10],
            "HPACK content-type index 31"
        );
        assert_eq!(headers.3[3] as usize, H2_404_CONTENT_TYPE.len());
        assert_eq!(&headers.3[4..], H2_404_CONTENT_TYPE);

        let data = frames
            .iter()
            .find(|(t, _, s, _)| *t == 0x00 && *s == expected_stream_id)
            .expect("expected DATA frame on target stream");
        assert_ne!(data.1 & 0x01, 0, "DATA must carry END_STREAM");
        assert_eq!(data.3.as_slice(), DECOY_404_BODY);

        let goaway = frames
            .iter()
            .find(|(t, _, s, _)| *t == 0x07 && *s == 0)
            .expect("expected GOAWAY frame");
        assert_eq!(goaway.3.len(), 8);
        assert_eq!(
            u32::from_be_bytes(goaway.3[..4].try_into().unwrap()),
            expected_stream_id
        );
        assert_eq!(u32::from_be_bytes(goaway.3[4..8].try_into().unwrap()), 0);
    }

    #[tokio::test]
    async fn ephemeral_p256_cert_and_ekm_mutual_auth_roundtrip() {
        crate::utils::init_crypto_provider();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let local_url: url::Url = format!("tls-stealth://{addr}").parse().unwrap();

        let server_url = local_url.clone();
        let server_task = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            upgrade_server(
                RuntimeTcpSocket::new(sock),
                server_url,
                "corp-stealth",
                "corp-secret",
                "",
                None,
                None,
            )
            .await
            .unwrap()
        });

        let client_sock = tokio::net::TcpStream::connect(addr).await.unwrap();
        let client_tunnel = upgrade_client(
            RuntimeTcpSocket::new(client_sock),
            local_url,
            "corp-stealth",
            "corp-secret",
            "",
        )
        .await
        .unwrap();
        let server_tunnel = server_task.await.unwrap();

        assert_eq!(
            client_tunnel.info().unwrap().tunnel_type,
            TLS_STEALTH_SCHEME
        );
        assert_eq!(
            server_tunnel.info().unwrap().tunnel_type,
            TLS_STEALTH_SCHEME
        );

        let (mut c_recv, mut c_send) = client_tunnel.split();
        let (mut s_recv, mut s_send) = server_tunnel.split();

        c_send
            .send(ZCPacket::new_with_payload(b"client-to-server-tls-stealth"))
            .await
            .unwrap();
        let from_client = s_recv.next().await.unwrap().unwrap();
        assert_eq!(from_client.payload(), b"client-to-server-tls-stealth");

        s_send
            .send(ZCPacket::new_with_payload(b"server-to-client-tls-stealth"))
            .await
            .unwrap();
        let from_server = c_recv.next().await.unwrap().unwrap();
        assert_eq!(from_server.payload(), b"server-to-client-tls-stealth");
    }

    #[tokio::test]
    async fn empty_secret_allows_matching_network_name_and_separates_names() {
        crate::utils::init_crypto_provider();
        assert_ne!(
            derive_tls_stealth_auth_key("mesh-alpha", ""),
            derive_tls_stealth_auth_key("mesh-beta", "")
        );

        let (client_sock, server_sock) = duplex_pair();
        let url: url::Url = "tls-stealth://127.0.0.1:11014".parse().unwrap();

        let (client_res, server_res) = tokio::join!(
            upgrade_client(client_sock, url.clone(), "open-mesh", "", ""),
            upgrade_server(server_sock, url, "open-mesh", "", "", None, None),
        );
        let client_tunnel = client_res.unwrap();
        let server_tunnel = server_res.unwrap();

        let (mut c_recv, mut c_send) = client_tunnel.split();
        let (mut s_recv, mut s_send) = server_tunnel.split();

        c_send
            .send(ZCPacket::new_with_payload(b"empty-secret-ping"))
            .await
            .unwrap();
        assert_eq!(
            s_recv.next().await.unwrap().unwrap().payload(),
            b"empty-secret-ping"
        );

        s_send
            .send(ZCPacket::new_with_payload(b"empty-secret-pong"))
            .await
            .unwrap();
        assert_eq!(
            c_recv.next().await.unwrap().unwrap().payload(),
            b"empty-secret-pong"
        );
    }

    #[tokio::test]
    async fn wrong_network_name_or_secret_serves_alpn_consistent_404_with_zero_easytier_bytes() {
        crate::utils::init_crypto_provider();
        let server_cfg =
            build_server_tls_config(&derive_auto_sni("prod-mesh", None), None, None).unwrap();
        let url: url::Url = "tls-stealth://127.0.0.1:11014".parse().unwrap();

        for (client_name, client_secret) in [
            ("wrong-mesh", "prod-secret"),
            ("prod-mesh", "wrong-secret"),
            ("prod-mesh", ""),
        ] {
            // 1. ALPN http/1.1 -> HTTP/1.1 404 decoy
            {
                let (client_sock, server_sock) = duplex_pair();
                let server_handle = tokio::spawn({
                    let server_cfg = server_cfg.clone();
                    let url = url.clone();
                    async move {
                        upgrade_server_with_config(
                            server_sock,
                            url,
                            "prod-mesh",
                            "prod-secret",
                            server_cfg,
                        )
                        .await
                    }
                });

                let tls_cfg = build_tls13_client_config(vec![ALPN_HTTP11.to_vec()]).unwrap();
                let connector = TlsConnector::from(Arc::new(tls_cfg));
                let sni = ServerName::try_from(derive_auto_sni("prod-mesh", None)).unwrap();
                let mut tls_stream = connector.connect(sni, client_sock).await.unwrap();
                let ekm = tls_stream
                    .get_ref()
                    .1
                    .export_keying_material([0u8; 32], EKM_LABEL, None)
                    .unwrap();
                let auth_key = derive_tls_stealth_auth_key(client_name, client_secret);
                let frame = encode_auth_frame(
                    &[0x11; NONCE_LEN],
                    &compute_client_mac(&auth_key, &ekm, &[0x11; NONCE_LEN]),
                );
                tls_stream.write_all(&frame).await.unwrap();
                tls_stream.flush().await.unwrap();

                let mut response = Vec::new();
                tls_stream.read_to_end(&mut response).await.unwrap();
                assert_no_easytier_bytes(&response);
                assert_eq!(response.as_slice(), HTTP11_404_RESPONSE);
                assert!(server_handle.await.unwrap().is_err());
            }

            // 2. ALPN h2 -> RFC 9113 SETTINGS + HEADERS(:status=404) + DATA + GOAWAY
            {
                let (client_sock, server_sock) = duplex_pair();
                let server_handle = tokio::spawn({
                    let server_cfg = server_cfg.clone();
                    let url = url.clone();
                    async move {
                        upgrade_server_with_config(
                            server_sock,
                            url,
                            "prod-mesh",
                            "prod-secret",
                            server_cfg,
                        )
                        .await
                    }
                });

                let tls_cfg = build_tls13_client_config(vec![ALPN_H2.to_vec()]).unwrap();
                let connector = TlsConnector::from(Arc::new(tls_cfg));
                let sni = ServerName::try_from(derive_auto_sni("prod-mesh", None)).unwrap();
                let mut tls_stream = connector.connect(sni, client_sock).await.unwrap();
                let ekm = tls_stream
                    .get_ref()
                    .1
                    .export_keying_material([0u8; 32], EKM_LABEL, None)
                    .unwrap();
                let auth_key = derive_tls_stealth_auth_key(client_name, client_secret);
                let frame = encode_auth_frame(
                    &[0x22; NONCE_LEN],
                    &compute_client_mac(&auth_key, &ekm, &[0x22; NONCE_LEN]),
                );
                tls_stream.write_all(&frame).await.unwrap();
                tls_stream.flush().await.unwrap();

                let mut response = Vec::new();
                tls_stream.read_to_end(&mut response).await.unwrap();
                assert_h2_404_sequence(&response, 1, false);
                assert!(server_handle.await.unwrap().is_err());
            }

            // 3. Also confirm upgrade_client fails cleanly on mismatched secret.
            let (client_sock, server_sock) = duplex_pair();
            let (client_res, server_res) = tokio::join!(
                upgrade_client(client_sock, url.clone(), client_name, client_secret, ""),
                upgrade_server_with_config(
                    server_sock,
                    url.clone(),
                    "prod-mesh",
                    "prod-secret",
                    server_cfg.clone()
                ),
            );
            assert!(client_res.is_err());
            assert!(server_res.is_err());
        }
    }

    #[tokio::test]
    async fn active_http11_and_http2_probes_receive_valid_404_matching_negotiated_alpn() {
        crate::utils::init_crypto_provider();
        let sni_str = derive_auto_sni("probe-mesh", None);
        let server_cfg = build_server_tls_config(&sni_str, None, None).unwrap();
        let url: url::Url = "tls-stealth://127.0.0.1:11014".parse().unwrap();

        // 1. Active HTTP/1.1 probe
        {
            let (client_sock, server_sock) = duplex_pair();
            let server_handle = tokio::spawn({
                let server_cfg = server_cfg.clone();
                let url = url.clone();
                async move {
                    upgrade_server_with_config(
                        server_sock,
                        url,
                        "probe-mesh",
                        "probe-secret",
                        server_cfg,
                    )
                    .await
                }
            });

            let tls_cfg = build_tls13_client_config(vec![ALPN_HTTP11.to_vec()]).unwrap();
            let connector = TlsConnector::from(Arc::new(tls_cfg));
            let mut tls_stream = connector
                .connect(ServerName::try_from(sni_str.clone()).unwrap(), client_sock)
                .await
                .unwrap();
            assert_eq!(tls_stream.get_ref().1.alpn_protocol(), Some(ALPN_HTTP11));

            tls_stream
                .write_all(b"GET / HTTP/1.1\r\nHost: edge.example.com\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            tls_stream.flush().await.unwrap();

            let mut response = Vec::new();
            tls_stream.read_to_end(&mut response).await.unwrap();
            assert_no_easytier_bytes(&response);
            assert_eq!(response.as_slice(), HTTP11_404_RESPONSE);
            assert!(server_handle.await.unwrap().is_err());
        }

        // 2. Active HTTP/2 probe (preface + SETTINGS + WINDOW_UPDATE + HEADERS on stream 3)
        {
            let (client_sock, server_sock) = duplex_pair();
            let server_handle = tokio::spawn({
                let server_cfg = server_cfg.clone();
                let url = url.clone();
                async move {
                    upgrade_server_with_config(
                        server_sock,
                        url,
                        "probe-mesh",
                        "probe-secret",
                        server_cfg,
                    )
                    .await
                }
            });

            let tls_cfg = build_tls13_client_config(vec![ALPN_H2.to_vec()]).unwrap();
            let connector = TlsConnector::from(Arc::new(tls_cfg));
            let mut tls_stream = connector
                .connect(ServerName::try_from(sni_str).unwrap(), client_sock)
                .await
                .unwrap();
            assert_eq!(tls_stream.get_ref().1.alpn_protocol(), Some(ALPN_H2));

            let mut probe = Vec::new();
            probe.extend_from_slice(H2_CLIENT_PREFACE);
            // Client SETTINGS (empty)
            append_h2_frame(&mut probe, 0x04, 0x00, 0, &[]);
            // Client WINDOW_UPDATE (stream 0, increment 65535)
            append_h2_frame(&mut probe, 0x08, 0x00, 0, &65535u32.to_be_bytes());
            // Client HEADERS on stream 3 (`:method: GET` = 0x82, `:path: /` = 0x84, `:scheme: https` = 0x87)
            append_h2_frame(&mut probe, 0x01, 0x05, 3, &[0x82, 0x84, 0x87]);
            tls_stream.write_all(&probe).await.unwrap();
            tls_stream.flush().await.unwrap();

            let mut response = Vec::new();
            tls_stream.read_to_end(&mut response).await.unwrap();
            assert_h2_404_sequence(&response, 3, true);
            assert!(server_handle.await.unwrap().is_err());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn slow_or_silent_probe_past_t_idle_receives_alpn_consistent_timeout() {
        crate::utils::init_crypto_provider();

        let mut min_seen = u64::MAX;
        let mut max_seen = 0u64;
        for _ in 0..100 {
            let ms = sample_server_idle_timeout().as_millis() as u64;
            assert!(
                (TLS_STEALTH_SERVER_IDLE_MIN_MS..=TLS_STEALTH_SERVER_IDLE_MAX_MS).contains(&ms),
                "sampled T_idle {ms}ms outside [10000, 15000]"
            );
            min_seen = min_seen.min(ms);
            max_seen = max_seen.max(ms);
        }
        assert!(min_seen < max_seen, "T_idle must be jittered");

        let sni_str = derive_auto_sni("idle-mesh", None);
        let server_cfg = build_server_tls_config(&sni_str, None, None).unwrap();
        let url: url::Url = "tls-stealth://127.0.0.1:11014".parse().unwrap();

        // 1. Silent/partial slowloris over http/1.1 ALPN -> HTTP/1.1 408 + close_notify
        for send_partial_magic in [false, true] {
            let (client_sock, server_sock) = duplex_pair();
            let server_handle = tokio::spawn({
                let server_cfg = server_cfg.clone();
                let url = url.clone();
                async move {
                    upgrade_server_with_config(
                        server_sock,
                        url,
                        "idle-mesh",
                        "idle-secret",
                        server_cfg,
                    )
                    .await
                }
            });

            let tls_cfg = build_tls13_client_config(vec![ALPN_HTTP11.to_vec()]).unwrap();
            let connector = TlsConnector::from(Arc::new(tls_cfg));
            let mut tls_stream = connector
                .connect(ServerName::try_from(sni_str.clone()).unwrap(), client_sock)
                .await
                .unwrap();

            if send_partial_magic {
                // Partial magic prefix stalls before completing header -> slowloris timeout path.
                tls_stream.write_all(b"ET").await.unwrap();
                tls_stream.flush().await.unwrap();
            }

            tokio::time::advance(Duration::from_millis(9_999)).await;
            tokio::task::yield_now().await;
            assert!(
                !server_handle.is_finished(),
                "server must not drop slow probe before T_idle minimum 10_000ms"
            );

            tokio::time::advance(Duration::from_millis(5_002)).await;
            let mut response = Vec::new();
            tls_stream.read_to_end(&mut response).await.unwrap();
            assert_no_easytier_bytes(&response);
            assert_eq!(response.as_slice(), HTTP11_408_RESPONSE);
            assert!(server_handle.await.unwrap().is_err());
        }

        // 2. Silent probe over h2 ALPN -> SETTINGS + GOAWAY(0, NO_ERROR) + close_notify
        {
            let (client_sock, server_sock) = duplex_pair();
            let server_handle = tokio::spawn({
                let server_cfg = server_cfg.clone();
                let url = url.clone();
                async move {
                    upgrade_server_with_config(
                        server_sock,
                        url,
                        "idle-mesh",
                        "idle-secret",
                        server_cfg,
                    )
                    .await
                }
            });

            let tls_cfg = build_tls13_client_config(vec![ALPN_H2.to_vec()]).unwrap();
            let connector = TlsConnector::from(Arc::new(tls_cfg));
            let mut tls_stream = connector
                .connect(ServerName::try_from(sni_str).unwrap(), client_sock)
                .await
                .unwrap();

            tokio::time::advance(Duration::from_millis(9_999)).await;
            tokio::task::yield_now().await;
            assert!(!server_handle.is_finished());

            tokio::time::advance(Duration::from_millis(5_002)).await;
            let mut response = Vec::new();
            tls_stream.read_to_end(&mut response).await.unwrap();
            assert_no_easytier_bytes(&response);
            let frames = parse_h2_frames(&response);
            assert_eq!(
                frames.len(),
                2,
                "expected SETTINGS + GOAWAY, got {frames:?}"
            );
            assert_eq!(frames[0].0, 0x04);
            assert_eq!(frames[1].0, 0x07);
            assert_eq!(frames[1].2, 0);
            assert_eq!(frames[1].3, [0u8; 8]);
            assert!(server_handle.await.unwrap().is_err());
        }
    }

    #[tokio::test]
    async fn pem_cert_and_key_override_and_invalid_path_failures() {
        crate::utils::init_crypto_provider();
        let certified = generate_simple_self_signed(vec!["pem.example.org".to_owned()]).unwrap();
        let expected_der = certified.cert.der().as_ref().to_vec();

        let mut cert_file = NamedTempFile::new().unwrap();
        cert_file
            .write_all(certified.cert.pem().as_bytes())
            .unwrap();
        let mut key_file = NamedTempFile::new().unwrap();
        key_file
            .write_all(certified.signing_key.serialize_pem().as_bytes())
            .unwrap();

        // Missing/partial/corrupted paths must fail cleanly.
        let missing = cert_file.path().with_file_name("missing-tls-stealth.pem");
        assert!(
            build_server_tls_config("pem.example.org", Some(&missing), Some(key_file.path()))
                .is_err()
        );
        assert!(
            build_server_tls_config("pem.example.org", Some(cert_file.path()), Some(&missing))
                .is_err()
        );
        assert!(build_server_tls_config("pem.example.org", Some(cert_file.path()), None).is_err());
        assert!(build_server_tls_config("pem.example.org", None, Some(key_file.path())).is_err());

        let mut bad_pem = NamedTempFile::new().unwrap();
        bad_pem.write_all(b"invalid pem content").unwrap();
        assert!(
            build_server_tls_config(
                "pem.example.org",
                Some(bad_pem.path()),
                Some(key_file.path())
            )
            .is_err()
        );

        // Verify valid PEM override is served verbatim on the wire and completes EKM auth.
        let (client_sock, server_sock) = duplex_pair();
        let server_cfg = build_server_tls_config(
            "ignored.example.org",
            Some(cert_file.path()),
            Some(key_file.path()),
        )
        .unwrap();
        let url: url::Url = "tls-stealth://127.0.0.1:11014?sni=pem.example.org"
            .parse()
            .unwrap();

        let server_handle = tokio::spawn({
            let url = url.clone();
            async move {
                upgrade_server_with_config(server_sock, url, "pem-mesh", "pem-secret", server_cfg)
                    .await
                    .unwrap()
            }
        });

        let tls_cfg = build_tls13_client_config(vec![ALPN_H2.to_vec()]).unwrap();
        let connector = TlsConnector::from(Arc::new(tls_cfg));
        let mut tls_stream = connector
            .connect(
                ServerName::try_from("pem.example.org").unwrap(),
                client_sock,
            )
            .await
            .unwrap();
        let peer_certs = tls_stream.get_ref().1.peer_certificates().unwrap();
        assert_eq!(peer_certs[0].as_ref(), expected_der.as_slice());

        // Complete EKM auth over that verified PEM TLS session.
        let ekm = tls_stream
            .get_ref()
            .1
            .export_keying_material([0u8; 32], EKM_LABEL, None)
            .unwrap();
        let auth_key = derive_tls_stealth_auth_key("pem-mesh", "pem-secret");
        let client_nonce = [0x44u8; NONCE_LEN];
        let frame = encode_auth_frame(
            &client_nonce,
            &compute_client_mac(&auth_key, &ekm, &client_nonce),
        );
        tls_stream.write_all(&frame).await.unwrap();
        tls_stream.flush().await.unwrap();

        let mut reply_hdr = [0u8; FIXED_AUTH_HEADER_LEN];
        tls_stream.read_exact(&mut reply_hdr).await.unwrap();
        assert_eq!(&reply_hdr[..4], AUTH_MAGIC);
        let server_nonce: &[u8; NONCE_LEN] = reply_hdr[4..20].try_into().unwrap();
        assert!(verify_server_mac(
            &auth_key,
            &ekm,
            &client_nonce,
            server_nonce,
            &reply_hdr[20..52]
        ));
        let pad_len = u16::from_be_bytes([reply_hdr[52], reply_hdr[53]]) as usize;
        if pad_len > 0 {
            let mut pad = vec![0u8; pad_len];
            tls_stream.read_exact(&mut pad).await.unwrap();
        }
        assert!(server_handle.await.is_ok());
    }

    #[tokio::test]
    async fn sni_precedence_and_alpn_query_validation() {
        crate::utils::init_crypto_provider();
        let auto_sni = derive_auto_sni("corp-mesh", None);

        // 1. SNI precedence: ?sni= > --stealth-sni > URL domain > derive_auto_sni
        let cases = [
            (
                "tls-stealth://198.51.100.10:11014?sni=query.example.org",
                "flag.example.net",
                "query.example.org",
            ),
            (
                "tls-stealth://edge.example.com:11014?sni=query.example.org",
                "flag.example.net",
                "query.example.org",
            ),
            (
                "tls-stealth://edge.example.com:11014",
                "flag.example.net",
                "flag.example.net",
            ),
            (
                "tls-stealth://edge.example.com:11014",
                "",
                "edge.example.com",
            ),
            ("tls-stealth://198.51.100.10:11014", "", auto_sni.as_str()),
            ("tls-stealth://localhost:11014", "", auto_sni.as_str()),
            ("tls-stealth://nas.local:11014", "", auto_sni.as_str()),
        ];
        for (raw_url, flag_sni, expected_sni) in cases {
            let url: url::Url = raw_url.parse().unwrap();
            assert_eq!(
                resolve_client_sni(&url, flag_sni, "corp-mesh"),
                expected_sni,
                "url={raw_url}"
            );
        }

        // Verify ClientHello SNI observed on the wire matches resolved precedence.
        let server_cfg = build_server_tls_config(&auto_sni, None, None).unwrap();
        let acceptor = TlsAcceptor::from(server_cfg);
        let (client_sock, server_sock) = duplex_pair();
        let url: url::Url = "tls-stealth://edge.example.com:11014?sni=wire.example.org"
            .parse()
            .unwrap();
        let server_task = tokio::spawn(async move {
            let tls_stream = acceptor.accept(server_sock).await.unwrap();
            tls_stream.get_ref().1.server_name().map(str::to_owned)
        });
        let _ = upgrade_client(client_sock, url, "corp-mesh", "secret", "flag.example.net").await;
        assert_eq!(
            server_task.await.unwrap().as_deref(),
            Some("wire.example.org")
        );

        // 2. ?alpn= validation
        assert_eq!(
            parse_client_alpn(&"tls-stealth://127.0.0.1:11014".parse().unwrap()).unwrap(),
            vec![ALPN_H2.to_vec(), ALPN_HTTP11.to_vec()]
        );
        assert_eq!(
            parse_client_alpn(&"tls-stealth://127.0.0.1:11014?alpn=h2".parse().unwrap()).unwrap(),
            vec![ALPN_H2.to_vec()]
        );
        assert_eq!(
            parse_client_alpn(
                &"tls-stealth://127.0.0.1:11014?alpn=http1.1"
                    .parse()
                    .unwrap()
            )
            .unwrap(),
            vec![ALPN_HTTP11.to_vec()]
        );
        assert_eq!(
            parse_client_alpn(
                &"tls-stealth://127.0.0.1:11014?alpn=http/1.1"
                    .parse()
                    .unwrap()
            )
            .unwrap(),
            vec![ALPN_HTTP11.to_vec()]
        );
        assert!(
            parse_client_alpn(&"tls-stealth://127.0.0.1:11014?alpn=h3".parse().unwrap()).is_err()
        );

        let (bad_client_sock, _bad_server_sock) = duplex_pair();
        assert!(
            upgrade_client(
                bad_client_sock,
                "tls-stealth://127.0.0.1:11014?alpn=invalid"
                    .parse()
                    .unwrap(),
                "corp-mesh",
                "secret",
                "",
            )
            .await
            .is_err()
        );
    }
}

use std::{path::Path, sync::Arc, time::Duration};

use anyhow::Context as _;
use easytier_core::tunnel::TunnelError;
use hmac::{Hmac, Mac};
use quinn::{
    ClientConfig, Connection, RecvStream, SendStream, ServerConfig,
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
};
use rand::{Rng as _, RngCore};
use sha2::{Digest, Sha256};

pub use crate::tunnel::stealth_tls::{
    ExporterBoundCertVerifier, derive_auto_sni, generate_ephemeral_p256_cert, is_usable_sni_domain,
    load_pem_cert_and_key, resolve_client_sni,
};

type HmacSha256 = Hmac<Sha256>;

pub const ALPN_H3: &[u8] = b"h3";
pub const EKM_LABEL: &[u8] = b"easytier-quic-hy2-v1";
pub const SERVER_AUTH_TIMEOUT: Duration = Duration::from_secs(3);
pub const CLIENT_AUTH_TIMEOUT: Duration = Duration::from_secs(5);
const H3_NO_ERROR_CODE: u32 = 0x0100;

/// RFC 9114 §6.2.1 unidirectional HTTP/3 Control Stream type (`0x00`).
pub const H3_STREAM_TYPE_CONTROL: u8 = 0x00;

/// RFC 9114 §7.2.8 reserved GREASE frame type (`0x1f * 0 + 0x21 = 0x21`, 1-byte varint).
pub const H3_GREASE_FRAME_TYPE: u8 = 0x21;
pub const MAX_AUTH_GREASE_PADDING_LEN: usize = 128;
const DGRAM_FRAG_CAP_TAG_LEN: usize = 8;
const DGRAM_FRAG_CAP_MIN_GREASE_LEN: usize = 16;
const DGRAM_FRAG_CAP_MAX_GREASE_LEN: usize = 96;
const DGRAM_FRAG_CAP_DOMAIN: &[u8] = b"et-hy2-cap-dgram-frag-v1";

/// RFC 9114 HTTP/3 `SETTINGS` frame (`type=0x04, len=0x05`, QPACK table cap=0, max field size=4096).
pub const H3_SETTINGS_FRAME: [u8; 7] = [0x04, 0x05, 0x01, 0x00, 0x06, 0x50, 0x00];

/// Client auth preface header on bidirectional Stream 0 (HTTP/3 `HEADERS` frame `type=0x01, len=58`,
/// QPACK Required Insert Count = 0, Delta Base = 0; `SETTINGS` travels on unidirectional stream `0x00`).
const CLIENT_PREFACE_HEADER: [u8; 4] = [
    0x01, 0x3a, // HEADERS frame (58-byte payload)
    0x00, 0x00, // QPACK Required Insert Count = 0, Delta Base = 0
];
const NONCE_LEN: usize = 16;
const HMAC_LEN: usize = 32;
const RX_BPS_LEN: usize = 8;
const CLIENT_AUTH_BODY_LEN: usize = NONCE_LEN + HMAC_LEN + RX_BPS_LEN; // 56 bytes
const CLIENT_PREFACE_FIXED_LEN: usize = CLIENT_PREFACE_HEADER.len() + CLIENT_AUTH_BODY_LEN; // 60 bytes

/// Server auth reply header on bidirectional Stream 0 (`HEADERS` frame `type=0x01, len=58`, QPACK `0x00, 0x00`).
const SERVER_REPLY_HEADER: [u8; 4] = [
    0x01, 0x3a, // HEADERS frame (58-byte payload)
    0x00, 0x00, // QPACK prefix
];
const SERVER_REPLY_FIXED_LEN: usize = SERVER_REPLY_HEADER.len() + CLIENT_AUTH_BODY_LEN; // 60 bytes

/// RFC 9114 / RFC 9204 compliant HTTP/3 `404 Not Found` response emitted on bidirectional Stream 0:
/// - `HEADERS` (`0x01`, QPACK static `:status=404` `[0xdb]`, `content-type=text/plain;charset=utf-8` `[0xf4]`)
/// - `DATA` (`0x00`, `"404 page not found\n"`)
///
/// Note: `SETTINGS` (`0x04`) is emitted exclusively on unidirectional Control Stream (`0x00`).
pub const H3_DECOY_404_BODY: &[u8] = b"404 page not found\n";
pub const H3_DECOY_404_RESPONSE: [u8; 27] = [
    0x01, 0x04, 0x00, 0x00, 0xdb,
    0xf4, // HEADERS (:status=404, content-type=text/plain;charset=utf-8)
    0x00, 0x13, // DATA (19 bytes)
    b'4', b'0', b'4', b' ', b'p', b'a', b'g', b'e', b' ', b'n', b'o', b't', b' ', b'f', b'o', b'u',
    b'n', b'd', b'\n',
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthOutcome {
    pub peer_rx_bps: u64,
    pub peer_supports_dgram_frag: bool,
}

pub fn derive_auth_secret_key(network_name: &str, network_secret: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"easytier-quic-hy2-auth-v2:");
    hasher.update((network_name.len() as u32).to_be_bytes());
    hasher.update(network_name.as_bytes());
    hasher.update((network_secret.len() as u32).to_be_bytes());
    hasher.update(network_secret.as_bytes());
    hasher.finalize().into()
}

pub fn build_server_quic_crypto(
    stealth_sni: &str,
    cert_path: Option<&Path>,
    key_path: Option<&Path>,
) -> anyhow::Result<Arc<QuicServerConfig>> {
    let tls_config = crate::tunnel::stealth_tls::build_tls13_server_config(
        stealth_sni,
        cert_path,
        key_path,
        vec![ALPN_H3.to_vec()],
    )?;
    let quic_crypto = QuicServerConfig::try_from(tls_config)
        .context("failed to create QuicServerConfig from TLS 1.3 config")?;
    Ok(Arc::new(quic_crypto))
}

pub fn build_client_quic_crypto() -> anyhow::Result<Arc<QuicClientConfig>> {
    let tls_config = crate::tunnel::stealth_tls::build_tls13_client_config(vec![ALPN_H3.to_vec()])?;
    let quic_crypto = QuicClientConfig::try_from(tls_config)
        .context("failed to create QuicClientConfig from TLS 1.3 config")?;
    Ok(Arc::new(quic_crypto))
}

pub fn build_server_config(
    crypto: Arc<QuicServerConfig>,
    transport: Arc<quinn::TransportConfig>,
) -> ServerConfig {
    let mut server_config = ServerConfig::with_crypto(crypto);
    server_config.transport_config(transport);
    server_config
}

pub fn build_client_config(
    crypto: Arc<QuicClientConfig>,
    transport: Arc<quinn::TransportConfig>,
) -> ClientConfig {
    let mut client_config = ClientConfig::new(crypto);
    client_config.transport_config(transport);
    client_config
}

fn export_session_ekm(conn: &Connection) -> Result<[u8; 32], TunnelError> {
    let mut ekm = [0u8; 32];
    conn.export_keying_material(&mut ekm, EKM_LABEL, b"")
        .map_err(|_| TunnelError::ProtocolError("quic-hy2 TLS 1.3 EKM export failed".to_owned()))?;
    Ok(ekm)
}

fn compute_client_mac(secret_key: &[u8; 32], ekm: &[u8; 32], client_nonce: &[u8; 16]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(secret_key).expect("HMAC accepts 32-byte key");
    mac.update(b"client");
    mac.update(ekm);
    mac.update(client_nonce);
    mac.finalize().into_bytes().into()
}

fn verify_client_mac(
    secret_key: &[u8; 32],
    ekm: &[u8; 32],
    client_nonce: &[u8; 16],
    tag: &[u8],
) -> bool {
    let mut mac = HmacSha256::new_from_slice(secret_key).expect("HMAC accepts 32-byte key");
    mac.update(b"client");
    mac.update(ekm);
    mac.update(client_nonce);
    mac.verify_slice(tag).is_ok()
}

fn compute_server_mac(
    secret_key: &[u8; 32],
    ekm: &[u8; 32],
    client_nonce: &[u8; 16],
    server_nonce: &[u8; 16],
) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(secret_key).expect("HMAC accepts 32-byte key");
    mac.update(b"server");
    mac.update(ekm);
    mac.update(client_nonce);
    mac.update(server_nonce);
    mac.finalize().into_bytes().into()
}

fn verify_server_mac(
    secret_key: &[u8; 32],
    ekm: &[u8; 32],
    client_nonce: &[u8; 16],
    server_nonce: &[u8; 16],
    tag: &[u8],
) -> bool {
    let mut mac = HmacSha256::new_from_slice(secret_key).expect("HMAC accepts 32-byte key");
    mac.update(b"server");
    mac.update(ekm);
    mac.update(client_nonce);
    mac.update(server_nonce);
    mac.verify_slice(tag).is_ok()
}

fn compute_dgram_frag_cap_tag(
    secret_key: &[u8; 32],
    ekm: &[u8; 32],
    sender_nonce: &[u8; NONCE_LEN],
) -> [u8; DGRAM_FRAG_CAP_TAG_LEN] {
    let mut mac = HmacSha256::new_from_slice(secret_key).expect("HMAC accepts 32-byte key");
    mac.update(DGRAM_FRAG_CAP_DOMAIN);
    mac.update(ekm);
    mac.update(sender_nonce);
    let digest = mac.finalize().into_bytes();
    let mut tag = [0u8; DGRAM_FRAG_CAP_TAG_LEN];
    tag.copy_from_slice(&digest[..DGRAM_FRAG_CAP_TAG_LEN]);
    tag
}

fn constant_time_eq_cap_tag(actual: &[u8], expected: &[u8; DGRAM_FRAG_CAP_TAG_LEN]) -> bool {
    if actual.len() != DGRAM_FRAG_CAP_TAG_LEN {
        return false;
    }
    let mut diff = 0u8;
    for (&a, &b) in actual.iter().zip(expected.iter()) {
        diff |= a ^ b;
    }
    std::hint::black_box(diff) == 0
}

/// Opens the RFC 9114 §6.2.1 unidirectional HTTP/3 Control Stream (`0x00 || SETTINGS`).
/// Caller must retain the returned `SendStream` for the lifetime of the connection so QUIC
/// does not emit `RESET_STREAM` (`H3_CLOSED_CRITICAL_STREAM`).
pub async fn open_h3_control_stream(
    conn: &Connection,
    timeout_dur: Duration,
) -> Result<SendStream, TunnelError> {
    let mut uni = tokio::time::timeout(timeout_dur, conn.open_uni())
        .await
        .map_err(TunnelError::Timeout)?
        .map_err(|e| {
            TunnelError::ProtocolError(format!("quic-hy2 open_uni H3 control stream failed: {e}"))
        })?;
    let _ = uni.set_priority(10);
    let mut ctrl = [0u8; 1 + H3_SETTINGS_FRAME.len()];
    ctrl[0] = H3_STREAM_TYPE_CONTROL;
    ctrl[1..].copy_from_slice(&H3_SETTINGS_FRAME);
    tokio::time::timeout(timeout_dur, uni.write_all(&ctrl))
        .await
        .map_err(TunnelError::Timeout)?
        .map_err(|e| {
            TunnelError::ProtocolError(format!("quic-hy2 H3 control SETTINGS write failed: {e}"))
        })?;
    Ok(uni)
}

pub fn append_random_h3_grease_frame(buf: &mut Vec<u8>) {
    let mut rng = rand::thread_rng();
    let pad_len = rng.gen_range(0..=MAX_AUTH_GREASE_PADDING_LEN);
    append_h3_grease_frame_with_len(buf, pad_len, &mut rng);
}

pub fn append_capability_h3_grease_frame(
    buf: &mut Vec<u8>,
    cap_tag: &[u8; DGRAM_FRAG_CAP_TAG_LEN],
) {
    let mut rng = rand::thread_rng();
    let pad_len = rng.gen_range(DGRAM_FRAG_CAP_MIN_GREASE_LEN..=DGRAM_FRAG_CAP_MAX_GREASE_LEN);
    let payload_start = {
        let clamped = pad_len.min(MAX_AUTH_GREASE_PADDING_LEN);
        buf.push(H3_GREASE_FRAME_TYPE);
        if clamped < 64 {
            buf.push(clamped as u8);
        } else {
            let encoded = 0x4000u16 | (clamped as u16);
            buf.extend_from_slice(&encoded.to_be_bytes());
        }
        let start = buf.len();
        buf.resize(start + clamped, 0);
        rng.fill_bytes(&mut buf[start..]);
        start
    };
    buf[payload_start..payload_start + DGRAM_FRAG_CAP_TAG_LEN].copy_from_slice(cap_tag);
}

pub fn append_h3_grease_frame_with_len(buf: &mut Vec<u8>, pad_len: usize, rng: &mut impl RngCore) {
    let clamped = pad_len.min(MAX_AUTH_GREASE_PADDING_LEN);
    buf.push(H3_GREASE_FRAME_TYPE);
    if clamped < 64 {
        buf.push(clamped as u8);
    } else {
        let encoded = 0x4000u16 | (clamped as u16);
        buf.extend_from_slice(&encoded.to_be_bytes());
    }
    let start = buf.len();
    buf.resize(start + clamped, 0);
    rng.fill_bytes(&mut buf[start..]);
}

async fn consume_h3_grease_frame(
    recv: &mut RecvStream,
    expected_cap_tag: &[u8; DGRAM_FRAG_CAP_TAG_LEN],
) -> Result<bool, TunnelError> {
    let mut header = [0u8; 2];
    recv.read_exact(&mut header).await.map_err(|e| {
        TunnelError::ProtocolError(format!("quic-hy2 GREASE frame header read failed: {e}"))
    })?;
    if header[0] != H3_GREASE_FRAME_TYPE {
        return Err(TunnelError::ProtocolError(format!(
            "quic-hy2 expected H3 GREASE frame 0x21, got 0x{:02x}",
            header[0]
        )));
    }
    let first = header[1];
    let pad_len = match first >> 6 {
        0 => usize::from(first & 0x3f),
        1 => {
            let mut low = [0u8; 1];
            recv.read_exact(&mut low).await.map_err(|e| {
                TunnelError::ProtocolError(format!("quic-hy2 GREASE length read failed: {e}"))
            })?;
            usize::from(u16::from_be_bytes([first & 0x3f, low[0]]))
        }
        _ => {
            return Err(TunnelError::ProtocolError(
                "quic-hy2 GREASE frame length exceeds allowed bound".to_owned(),
            ));
        }
    };
    if pad_len > MAX_AUTH_GREASE_PADDING_LEN {
        return Err(TunnelError::ProtocolError(
            "quic-hy2 GREASE padding exceeds 128 bytes".to_owned(),
        ));
    }
    let mut discard = [0u8; MAX_AUTH_GREASE_PADDING_LEN];
    if pad_len > 0 {
        recv.read_exact(&mut discard[..pad_len])
            .await
            .map_err(|e| {
                TunnelError::ProtocolError(format!("quic-hy2 GREASE payload read failed: {e}"))
            })?;
    }
    Ok(pad_len >= DGRAM_FRAG_CAP_TAG_LEN
        && constant_time_eq_cap_tag(&discard[..DGRAM_FRAG_CAP_TAG_LEN], expected_cap_tag))
}

/// Performs client-side mutual TLS 1.3 exporter authentication on Control Stream 0.
pub async fn client_authenticate_stream0(
    conn: &Connection,
    send: &mut SendStream,
    recv: &mut RecvStream,
    secret_key: &[u8; 32],
    local_rx_bps: u64,
) -> Result<(SendStream, AuthOutcome), TunnelError> {
    let deadline = tokio::time::Instant::now() + CLIENT_AUTH_TIMEOUT;
    let ekm = export_session_ekm(conn)?;
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    let ctrl_send = open_h3_control_stream(conn, remaining).await?;

    let mut client_nonce = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut client_nonce);
    let client_mac = compute_client_mac(secret_key, &ekm, &client_nonce);

    let client_cap_tag = compute_dgram_frag_cap_tag(secret_key, &ekm, &client_nonce);
    let mut preface =
        Vec::with_capacity(CLIENT_PREFACE_FIXED_LEN + 3 + MAX_AUTH_GREASE_PADDING_LEN);
    preface.extend_from_slice(&CLIENT_PREFACE_HEADER);
    preface.extend_from_slice(&client_nonce);
    preface.extend_from_slice(&client_mac);
    preface.extend_from_slice(&local_rx_bps.to_be_bytes());
    append_capability_h3_grease_frame(&mut preface, &client_cap_tag);

    tokio::time::timeout_at(deadline, async {
        send.write_all(&preface)
            .await
            .map_err(|e| TunnelError::ProtocolError(format!("quic-hy2 auth write failed: {e}")))?;

        let mut reply = [0u8; SERVER_REPLY_FIXED_LEN];
        recv.read_exact(&mut reply).await.map_err(|e| {
            TunnelError::ProtocolError(format!("quic-hy2 server auth read failed: {e}"))
        })?;

        if reply[..SERVER_REPLY_HEADER.len()] != SERVER_REPLY_HEADER {
            return Err(TunnelError::ProtocolError(
                "quic-hy2 server rejected auth or returned HTTP/3 decoy".to_owned(),
            ));
        }

        let reply_body = &reply[SERVER_REPLY_HEADER.len()..];
        let mut server_nonce = [0u8; NONCE_LEN];
        server_nonce.copy_from_slice(&reply_body[..NONCE_LEN]);
        let server_tag = &reply_body[NONCE_LEN..NONCE_LEN + HMAC_LEN];
        if !verify_server_mac(secret_key, &ekm, &client_nonce, &server_nonce, server_tag) {
            return Err(TunnelError::ProtocolError(
                "quic-hy2 server mutual HMAC verification failed".to_owned(),
            ));
        }

        let expected_server_cap = compute_dgram_frag_cap_tag(secret_key, &ekm, &server_nonce);
        let peer_supports_dgram_frag = consume_h3_grease_frame(recv, &expected_server_cap).await?;

        let mut rx_bps_bytes = [0u8; RX_BPS_LEN];
        rx_bps_bytes.copy_from_slice(&reply_body[NONCE_LEN + HMAC_LEN..]);
        Ok((
            ctrl_send,
            AuthOutcome {
                peer_rx_bps: u64::from_be_bytes(rx_bps_bytes),
                peer_supports_dgram_frag,
            },
        ))
    })
    .await
    .map_err(TunnelError::Timeout)?
}

async fn emit_h3_decoy_and_close(conn: &Connection, mut send: SendStream, _ctrl_send: SendStream) {
    if send.write_all(&H3_DECOY_404_RESPONSE).await.is_ok() && send.finish().is_ok() {
        // Wait briefly for the prober to ACK the 404 frames before closing the connection.
        let _ = tokio::time::timeout(Duration::from_millis(500), send.stopped()).await;
    }
    conn.close(H3_NO_ERROR_CODE.into(), b"");
}

enum PrefaceReadResult {
    Complete([u8; CLIENT_PREFACE_FIXED_LEN]),
    InvalidOrProbe,
}

async fn read_client_preface_or_detect_probe(recv: &mut RecvStream) -> PrefaceReadResult {
    let mut buf = [0u8; CLIENT_PREFACE_FIXED_LEN];
    let mut filled = 0usize;

    while filled < CLIENT_PREFACE_FIXED_LEN {
        match recv.read(&mut buf[filled..]).await {
            Ok(Some(0)) | Ok(None) | Err(_) => return PrefaceReadResult::InvalidOrProbe,
            Ok(Some(n)) => {
                filled += n;
                let header_checked = filled.min(CLIENT_PREFACE_HEADER.len());
                if buf[..header_checked] != CLIENT_PREFACE_HEADER[..header_checked] {
                    // Diverged from EasyTier preface (e.g. real HTTP/3 GET/HEAD probe):
                    // respond immediately with HTTP/3 404 decoy without waiting 3s!
                    return PrefaceReadResult::InvalidOrProbe;
                }
            }
        }
    }

    PrefaceReadResult::Complete(buf)
}

/// Accepts Control Stream 0 on an incoming QUIC connection, eagerly opening the RFC 9114
/// unidirectional HTTP/3 Control Stream (`0x00 || SETTINGS`), enforcing mutual TLS 1.3 EKM HMAC
/// authentication within a single cumulative 3s deadline, and serving an RFC 9114/9204 HTTP/3
/// `404` decoy (outside any concurrency permit) to any unauthorized probe.
pub async fn server_authenticate_connection(
    conn: &Connection,
    secret_key: &[u8; 32],
    server_rx_bps: u64,
) -> Result<(SendStream, RecvStream, SendStream, AuthOutcome), TunnelError> {
    server_authenticate_connection_with_permit(conn, secret_key, server_rx_bps, None).await
}

pub async fn server_authenticate_connection_with_permit(
    conn: &Connection,
    secret_key: &[u8; 32],
    server_rx_bps: u64,
    mut permit: Option<tokio::sync::OwnedSemaphorePermit>,
) -> Result<(SendStream, RecvStream, SendStream, AuthOutcome), TunnelError> {
    let deadline = tokio::time::Instant::now() + SERVER_AUTH_TIMEOUT;
    let ekm = export_session_ekm(conn)?;
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    let ctrl_send = open_h3_control_stream(conn, remaining).await?;

    let accepted = tokio::time::timeout_at(deadline, conn.accept_bi()).await;
    let (mut send, mut recv) = match accepted {
        Ok(Ok(streams)) => streams,
        Ok(Err(err)) => {
            drop(permit.take());
            conn.close(H3_NO_ERROR_CODE.into(), b"");
            return Err(TunnelError::ProtocolError(format!(
                "quic-hy2 accept_bi failed: {err}"
            )));
        }
        Err(_) => {
            // Prober opened TLS/QUIC session without opening a request stream: unidirectional
            // HTTP/3 control stream SETTINGS was already sent; close cleanly with H3_NO_ERROR.
            drop(permit.take());
            conn.close(H3_NO_ERROR_CODE.into(), b"");
            drop(ctrl_send);
            return Err(TunnelError::InvalidPacket(
                "quic-hy2 idle probe closed cleanly".to_owned(),
            ));
        }
    };
    let _ = send.set_priority(10);

    let preface =
        match tokio::time::timeout_at(deadline, read_client_preface_or_detect_probe(&mut recv))
            .await
        {
            Ok(PrefaceReadResult::Complete(buf)) => buf,
            Ok(PrefaceReadResult::InvalidOrProbe) | Err(_) => {
                drop(permit.take());
                emit_h3_decoy_and_close(conn, send, ctrl_send).await;
                return Err(TunnelError::InvalidPacket(
                    "quic-hy2 unauthorized probe served HTTP/3 404 decoy".to_owned(),
                ));
            }
        };

    let body = &preface[CLIENT_PREFACE_HEADER.len()..];
    let mut client_nonce = [0u8; NONCE_LEN];
    client_nonce.copy_from_slice(&body[..NONCE_LEN]);
    let client_tag = &body[NONCE_LEN..NONCE_LEN + HMAC_LEN];

    if !verify_client_mac(secret_key, &ekm, &client_nonce, client_tag) {
        drop(permit.take());
        emit_h3_decoy_and_close(conn, send, ctrl_send).await;
        return Err(TunnelError::InvalidPacket(
            "quic-hy2 wrong network secret served HTTP/3 404 decoy".to_owned(),
        ));
    }

    let expected_client_cap = compute_dgram_frag_cap_tag(secret_key, &ekm, &client_nonce);
    let peer_supports_dgram_frag = match tokio::time::timeout_at(
        deadline,
        consume_h3_grease_frame(&mut recv, &expected_client_cap),
    )
    .await
    .map_err(TunnelError::Timeout)
    .and_then(|res| res)
    {
        Ok(supported) => supported,
        Err(err) => {
            drop(permit.take());
            emit_h3_decoy_and_close(conn, send, ctrl_send).await;
            return Err(err);
        }
    };

    let mut rx_bps_bytes = [0u8; RX_BPS_LEN];
    rx_bps_bytes.copy_from_slice(&body[NONCE_LEN + HMAC_LEN..]);
    let peer_rx_bps = u64::from_be_bytes(rx_bps_bytes);

    let mut server_nonce = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut server_nonce);
    let server_mac = compute_server_mac(secret_key, &ekm, &client_nonce, &server_nonce);
    let server_cap_tag = compute_dgram_frag_cap_tag(secret_key, &ekm, &server_nonce);

    let mut reply = Vec::with_capacity(SERVER_REPLY_FIXED_LEN + 3 + MAX_AUTH_GREASE_PADDING_LEN);
    reply.extend_from_slice(&SERVER_REPLY_HEADER);
    reply.extend_from_slice(&server_nonce);
    reply.extend_from_slice(&server_mac);
    reply.extend_from_slice(&server_rx_bps.to_be_bytes());
    append_capability_h3_grease_frame(&mut reply, &server_cap_tag);

    tokio::time::timeout_at(deadline, send.write_all(&reply))
        .await
        .map_err(TunnelError::Timeout)?
        .map_err(|e| {
            TunnelError::ProtocolError(format!("quic-hy2 server auth write failed: {e}"))
        })?;

    Ok((
        send,
        recv,
        ctrl_send,
        AuthOutcome {
            peer_rx_bps,
            peer_supports_dgram_frag,
        },
    ))
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use rcgen::generate_simple_self_signed;
    use rustls::pki_types::ServerName;
    use tempfile::NamedTempFile;

    use super::*;

    #[test]
    fn derive_auto_sni_is_deterministic_valid_dns_and_never_cloudflare() {
        for network_name in ["", "corp-mesh", "mesh-alpha", "mesh-beta"] {
            let sni_a = derive_auto_sni(network_name, None);
            let sni_b = derive_auto_sni(network_name, Some("203.0.113.10"));
            assert_eq!(sni_a, sni_b, "auto-sni must not vary by peer_hint");
            assert_ne!(sni_a, "www.cloudflare.com");
            assert!(
                ServerName::try_from(sni_a.clone()).is_ok(),
                "invalid DNS ServerName: {sni_a}"
            );
        }
        assert_ne!(
            derive_auto_sni("mesh-alpha", None),
            derive_auto_sni("mesh-beta", None)
        );
    }

    #[test]
    fn resolve_client_sni_precedence_and_non_routable_domain_skipping() {
        let auto_corp = derive_auto_sni("corp-mesh", None);
        let cases = [
            (
                "quic-hy2://198.51.100.10:11014?sni=cdn.example.org",
                "flag.example.net",
                "cdn.example.org",
            ),
            (
                "quic-hy2://198.51.100.10:11014",
                "flag.example.net",
                "flag.example.net",
            ),
            ("quic-hy2://edge.example.com:11014", "", "edge.example.com"),
            ("quic-hy2://198.51.100.10:11014", "", auto_corp.as_str()),
            ("quic-hy2://[2001:db8::1]:11014", "", auto_corp.as_str()),
            ("quic-hy2://localhost:11014", "", auto_corp.as_str()),
            ("quic-hy2://printer.local:11014", "", auto_corp.as_str()),
        ];

        for (raw_url, flag_sni, expected) in cases {
            let url: url::Url = raw_url.parse().unwrap();
            assert_eq!(
                resolve_client_sni(&url, flag_sni, "corp-mesh"),
                expected,
                "url={raw_url}"
            );
        }
    }

    #[test]
    fn build_server_quic_crypto_loads_valid_pem_pair_and_rejects_invalid_or_partial() {
        crate::utils::init_crypto_provider();
        let certified = generate_simple_self_signed(vec!["custom.example.net".to_owned()]).unwrap();
        let mut cert_file = NamedTempFile::new().unwrap();
        cert_file
            .write_all(certified.cert.pem().as_bytes())
            .unwrap();
        let mut key_file = NamedTempFile::new().unwrap();
        key_file
            .write_all(certified.signing_key.serialize_pem().as_bytes())
            .unwrap();

        assert!(
            build_server_quic_crypto(
                "ignored.example.com",
                Some(cert_file.path()),
                Some(key_file.path()),
            )
            .is_ok()
        );

        assert!(
            build_server_quic_crypto("auto.example.com", Some(cert_file.path()), None).is_err(),
            "half-configured cert path must fail fast"
        );
        assert!(
            build_server_quic_crypto("auto.example.com", None, Some(key_file.path())).is_err(),
            "half-configured key path must fail fast"
        );

        let missing = cert_file
            .path()
            .with_file_name("does-not-exist-stealth.pem");
        assert!(
            build_server_quic_crypto("auto.example.com", Some(&missing), Some(key_file.path()))
                .is_err()
        );

        let mut bad_cert = NamedTempFile::new().unwrap();
        bad_cert.write_all(b"not a pem certificate").unwrap();
        assert!(
            build_server_quic_crypto(
                "auto.example.com",
                Some(bad_cert.path()),
                Some(key_file.path()),
            )
            .is_err()
        );
    }
}

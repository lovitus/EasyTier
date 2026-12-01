use std::{sync::Arc, time::Duration};

use anyhow::Context as _;
use easytier_core::tunnel::TunnelError;
use hmac::{Hmac, Mac};
use quinn::{
    ClientConfig, Connection, RecvStream, SendStream, ServerConfig,
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
};
use rand::RngCore;
use rcgen::{CertificateParams, KeyPair, PKCS_ECDSA_P256_SHA256};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

pub const ALPN_H3: &[u8] = b"h3";
pub const DEFAULT_FALLBACK_SNI: &str = "www.cloudflare.com";
pub const EKM_LABEL: &[u8] = b"easytier-quic-hy2-v1";
pub const SERVER_AUTH_TIMEOUT: Duration = Duration::from_secs(3);
pub const CLIENT_AUTH_TIMEOUT: Duration = Duration::from_secs(5);
const H3_NO_ERROR_CODE: u32 = 0x0100;

/// RFC 9114 HTTP/3 `SETTINGS` frame (`type=0x04, len=0x05`, QPACK table cap=0, max field size=4096).
pub const H3_SETTINGS_FRAME: [u8; 7] = [0x04, 0x05, 0x01, 0x00, 0x06, 0x50, 0x00];

/// Client auth preface header (`SETTINGS` + HTTP/3 `HEADERS` frame header `type=0x01, len=58`, QPACK prefix `0x00, 0x00`).
const CLIENT_PREFACE_HEADER: [u8; 11] = [
    0x04, 0x05, 0x01, 0x00, 0x06, 0x50, 0x00, // SETTINGS
    0x01, 0x3a, // HEADERS frame (58-byte payload)
    0x00, 0x00, // QPACK Required Insert Count = 0, Delta Base = 0
];
const NONCE_LEN: usize = 16;
const HMAC_LEN: usize = 32;
const RX_BPS_LEN: usize = 8;
const CLIENT_AUTH_BODY_LEN: usize = NONCE_LEN + HMAC_LEN + RX_BPS_LEN; // 56 bytes
const CLIENT_PREFACE_TOTAL_LEN: usize = CLIENT_PREFACE_HEADER.len() + CLIENT_AUTH_BODY_LEN; // 67 bytes

/// Server auth reply header (`SETTINGS` + HTTP/3 `HEADERS` frame header `type=0x01, len=58`, QPACK prefix `0x00, 0x00`).
const SERVER_REPLY_HEADER: [u8; 11] = [
    0x04, 0x05, 0x01, 0x00, 0x06, 0x50, 0x00, // SETTINGS
    0x01, 0x3a, // HEADERS frame (58-byte payload)
    0x00, 0x00, // QPACK prefix
];
const SERVER_REPLY_TOTAL_LEN: usize = SERVER_REPLY_HEADER.len() + CLIENT_AUTH_BODY_LEN; // 67 bytes

/// Realistic RFC 9114 / RFC 9204 HTTP/3 `404 Not Found` response emitted to active probers:
/// - `SETTINGS` (`0x04`)
/// - `HEADERS` (`0x01`, QPACK static `:status=404` `0xdb`, `content-type=text/plain;charset=utf-8` `0xdf`)
/// - `DATA` (`0x00`, `"404 page not found\n"`)
pub const H3_DECOY_404_BODY: &[u8] = b"404 page not found\n";
pub const H3_DECOY_404_RESPONSE: [u8; 34] = [
    0x04, 0x05, 0x01, 0x00, 0x06, 0x50, 0x00, // SETTINGS
    0x01, 0x04, 0x00, 0x00, 0xdb, 0xdf, // HEADERS (:status=404, text/plain)
    0x00, 0x13, // DATA (19 bytes)
    b'4', b'0', b'4', b' ', b'p', b'a', b'g', b'e', b' ', b'n', b'o', b't', b' ', b'f', b'o', b'u',
    b'n', b'd', b'\n',
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthOutcome {
    pub peer_rx_bps: u64,
}

pub fn derive_auth_secret_key(network_name: &str, network_secret: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"easytier-quic-hy2-auth-v1:");
    hasher.update(network_name.as_bytes());
    hasher.update(b":");
    hasher.update(network_secret.as_bytes());
    hasher.finalize().into()
}

pub fn resolve_client_sni(url: &url::Url, flags_stealth_sni: &str) -> String {
    if let Some(sni) = url
        .query_pairs()
        .find(|(k, _)| k.eq_ignore_ascii_case("sni"))
        .map(|(_, v)| v.trim().to_owned())
        .filter(|v| !v.is_empty())
    {
        return sni;
    }

    let trimmed_flag = flags_stealth_sni.trim();
    if !trimmed_flag.is_empty() {
        return trimmed_flag.to_owned();
    }

    if let Some(url::Host::Domain(domain)) = url.host() {
        let trimmed = domain.trim();
        if !trimmed.is_empty() && trimmed.parse::<std::net::IpAddr>().is_err() {
            return trimmed.to_owned();
        }
    }

    DEFAULT_FALLBACK_SNI.to_owned()
}

#[derive(Debug)]
struct ExporterBoundCertVerifier {
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ExporterBoundCertVerifier {
    fn new(provider: Arc<rustls::crypto::CryptoProvider>) -> Arc<Self> {
        Arc::new(Self { provider })
    }
}

impl rustls::client::danger::ServerCertVerifier for ExporterBoundCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        // Ephemeral server X.509 cert is accepted at the TLS record layer; mutual peer identity
        // is cryptographically bound to this exact TLS 1.3 session via RFC 5705/8446 EKM HMAC
        // before any EasyTier frame is sent or accepted.
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

pub fn generate_ephemeral_p256_cert()
-> anyhow::Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .context("failed to generate ECDSA P-256 keypair")?;
    let params = CertificateParams::new(vec![
        DEFAULT_FALLBACK_SNI.to_owned(),
        "localhost".to_owned(),
    ])
    .context("failed to construct certificate params")?;
    let cert = params
        .self_signed(&key_pair)
        .context("failed to self-sign ECDSA P-256 certificate")?;
    let cert_der = cert.der().clone();
    let priv_der = PrivatePkcs8KeyDer::from(key_pair.serialize_der());
    Ok((vec![cert_der], priv_der.into()))
}

pub fn build_server_quic_crypto() -> anyhow::Result<Arc<QuicServerConfig>> {
    let (certs, key) = generate_ephemeral_p256_cert()?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls_config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("TLS 1.3 unavailable in ring provider")?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("failed to build rustls ServerConfig")?;
    tls_config.alpn_protocols = vec![ALPN_H3.to_vec()];
    tls_config.max_early_data_size = 0;

    let quic_crypto = QuicServerConfig::try_from(tls_config)
        .context("failed to create QuicServerConfig from TLS 1.3 config")?;
    Ok(Arc::new(quic_crypto))
}

pub fn build_client_quic_crypto() -> anyhow::Result<Arc<QuicClientConfig>> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls_config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("TLS 1.3 unavailable in ring provider")?
        .dangerous()
        .with_custom_certificate_verifier(ExporterBoundCertVerifier::new(provider))
        .with_no_client_auth();
    tls_config.alpn_protocols = vec![ALPN_H3.to_vec()];
    tls_config.enable_sni = true;
    tls_config.enable_early_data = false;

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

/// Performs client-side mutual TLS 1.3 exporter authentication on Control Stream 0.
pub async fn client_authenticate_stream0(
    conn: &Connection,
    send: &mut SendStream,
    recv: &mut RecvStream,
    secret_key: &[u8; 32],
    local_rx_bps: u64,
) -> Result<AuthOutcome, TunnelError> {
    let ekm = export_session_ekm(conn)?;
    let mut client_nonce = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut client_nonce);
    let client_mac = compute_client_mac(secret_key, &ekm, &client_nonce);

    let mut preface = [0u8; CLIENT_PREFACE_TOTAL_LEN];
    preface[..CLIENT_PREFACE_HEADER.len()].copy_from_slice(&CLIENT_PREFACE_HEADER);
    let body = &mut preface[CLIENT_PREFACE_HEADER.len()..];
    body[..NONCE_LEN].copy_from_slice(&client_nonce);
    body[NONCE_LEN..NONCE_LEN + HMAC_LEN].copy_from_slice(&client_mac);
    body[NONCE_LEN + HMAC_LEN..].copy_from_slice(&local_rx_bps.to_be_bytes());

    tokio::time::timeout(CLIENT_AUTH_TIMEOUT, async {
        send.write_all(&preface)
            .await
            .map_err(|e| TunnelError::ProtocolError(format!("quic-hy2 auth write failed: {e}")))?;

        let mut reply = [0u8; SERVER_REPLY_TOTAL_LEN];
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

        let mut rx_bps_bytes = [0u8; RX_BPS_LEN];
        rx_bps_bytes.copy_from_slice(&reply_body[NONCE_LEN + HMAC_LEN..]);
        Ok(AuthOutcome {
            peer_rx_bps: u64::from_be_bytes(rx_bps_bytes),
        })
    })
    .await
    .map_err(TunnelError::Timeout)?
}

async fn emit_h3_decoy_and_close(conn: &Connection, mut send: SendStream) {
    if send.write_all(&H3_DECOY_404_RESPONSE).await.is_ok() && send.finish().is_ok() {
        // Wait briefly for the prober to ACK the 404 frames before closing the connection.
        let _ = tokio::time::timeout(Duration::from_millis(500), send.stopped()).await;
    }
    conn.close(H3_NO_ERROR_CODE.into(), b"");
}

enum PrefaceReadResult {
    Complete([u8; CLIENT_PREFACE_TOTAL_LEN]),
    InvalidOrProbe,
}

async fn read_client_preface_or_detect_probe(recv: &mut RecvStream) -> PrefaceReadResult {
    let mut buf = [0u8; CLIENT_PREFACE_TOTAL_LEN];
    let mut filled = 0usize;

    while filled < CLIENT_PREFACE_TOTAL_LEN {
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

/// Accepts Control Stream 0 on an incoming QUIC connection, enforcing mutual TLS 1.3 EKM HMAC
/// authentication within 3s and serving a realistic HTTP/3 `404` decoy to any unauthorized probe.
pub async fn server_authenticate_connection(
    conn: &Connection,
    secret_key: &[u8; 32],
    server_rx_bps: u64,
) -> Result<(SendStream, RecvStream, AuthOutcome), TunnelError> {
    let ekm = export_session_ekm(conn)?;

    let accepted = tokio::time::timeout(SERVER_AUTH_TIMEOUT, conn.accept_bi()).await;
    let (mut send, mut recv) = match accepted {
        Ok(Ok(streams)) => streams,
        Ok(Err(err)) => {
            conn.close(H3_NO_ERROR_CODE.into(), b"");
            return Err(TunnelError::ProtocolError(format!(
                "quic-hy2 accept_bi failed: {err}"
            )));
        }
        Err(_) => {
            // Prober opened TLS/QUIC session without opening a request stream: emit HTTP/3
            // control stream SETTINGS if permitted, then close cleanly with H3_NO_ERROR.
            if let Ok(Ok(mut uni)) =
                tokio::time::timeout(Duration::from_millis(200), conn.open_uni()).await
            {
                let mut ctrl = Vec::with_capacity(1 + H3_SETTINGS_FRAME.len());
                ctrl.push(0x00); // HTTP/3 Control Stream type
                ctrl.extend_from_slice(&H3_SETTINGS_FRAME);
                let _ = uni.write_all(&ctrl).await;
                let _ = uni.finish();
                let _ = tokio::time::timeout(Duration::from_millis(200), uni.stopped()).await;
            }
            conn.close(H3_NO_ERROR_CODE.into(), b"");
            return Err(TunnelError::InvalidPacket(
                "quic-hy2 idle probe closed cleanly".to_owned(),
            ));
        }
    };

    let preface = match tokio::time::timeout(
        SERVER_AUTH_TIMEOUT,
        read_client_preface_or_detect_probe(&mut recv),
    )
    .await
    {
        Ok(PrefaceReadResult::Complete(buf)) => buf,
        Ok(PrefaceReadResult::InvalidOrProbe) | Err(_) => {
            emit_h3_decoy_and_close(conn, send).await;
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
        emit_h3_decoy_and_close(conn, send).await;
        return Err(TunnelError::InvalidPacket(
            "quic-hy2 wrong network secret served HTTP/3 404 decoy".to_owned(),
        ));
    }

    let mut rx_bps_bytes = [0u8; RX_BPS_LEN];
    rx_bps_bytes.copy_from_slice(&body[NONCE_LEN + HMAC_LEN..]);
    let peer_rx_bps = u64::from_be_bytes(rx_bps_bytes);

    let mut server_nonce = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut server_nonce);
    let server_mac = compute_server_mac(secret_key, &ekm, &client_nonce, &server_nonce);

    let mut reply = [0u8; SERVER_REPLY_TOTAL_LEN];
    reply[..SERVER_REPLY_HEADER.len()].copy_from_slice(&SERVER_REPLY_HEADER);
    let reply_body = &mut reply[SERVER_REPLY_HEADER.len()..];
    reply_body[..NONCE_LEN].copy_from_slice(&server_nonce);
    reply_body[NONCE_LEN..NONCE_LEN + HMAC_LEN].copy_from_slice(&server_mac);
    reply_body[NONCE_LEN + HMAC_LEN..].copy_from_slice(&server_rx_bps.to_be_bytes());

    tokio::time::timeout(SERVER_AUTH_TIMEOUT, send.write_all(&reply))
        .await
        .map_err(TunnelError::Timeout)?
        .map_err(|e| {
            TunnelError::ProtocolError(format!("quic-hy2 server auth write failed: {e}"))
        })?;

    Ok((send, recv, AuthOutcome { peer_rx_bps }))
}

use std::{path::Path, sync::Arc, time::Duration};

use anyhow::Context as _;
use blake2::{Blake2b, Digest as _, digest::consts::U32};
use chrono::{Datelike as _, Duration as ChronoDuration, Utc};
use easytier_core::tunnel::TunnelError;
use hmac::{Hmac, Mac};
use quinn::{
    ClientConfig, Connection, RecvStream, SendStream, ServerConfig,
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
};
use rand::{Rng as _, RngCore};
use rcgen::{
    CertificateParams, DistinguishedName, DnType, KeyPair, PKCS_ECDSA_P256_SHA256, SerialNumber,
    date_time_ymd,
};
use rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime, pem::PemObject as _,
};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;
type Blake2b256 = Blake2b<U32>;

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

/// Deterministically derives a neutral RFC 1035 multi-label DNS hostname from
/// `network_name` using `BLAKE2b-256("easytier-auto-sni-v1:" || len || network_name)`.
///
/// Independent of `network_secret` so ClientHello SNI never leaks secret entropy.
pub fn derive_auto_sni(network_name: &str, _peer_hint: Option<&str>) -> String {
    let mut hasher = Blake2b256::new();
    hasher.update(b"easytier-auto-sni-v1:");
    hasher.update((network_name.len() as u32).to_be_bytes());
    hasher.update(network_name.as_bytes());
    let digest: [u8; 32] = hasher.finalize().into();

    format!(
        "edge-{:02x}{:02x}{:02x}{:02x}.net-{:02x}{:02x}{:02x}{:02x}.com",
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7]
    )
}

fn is_usable_sni_domain(domain: &str) -> bool {
    let trimmed = domain.trim().trim_end_matches('.');
    if trimmed.is_empty() || trimmed.parse::<std::net::IpAddr>().is_ok() {
        return false;
    }
    if trimmed.eq_ignore_ascii_case("localhost") || trimmed.to_ascii_lowercase().ends_with(".local")
    {
        return false;
    }
    ServerName::try_from(trimmed.to_owned()).is_ok()
}

pub fn resolve_client_sni(url: &url::Url, flags_stealth_sni: &str, network_name: &str) -> String {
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
        if is_usable_sni_domain(trimmed) {
            return trimmed.to_owned();
        }
    }

    derive_auto_sni(network_name, url.host_str())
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

pub fn generate_ephemeral_p256_cert(
    stealth_sni: &str,
) -> anyhow::Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let trimmed = stealth_sni.trim();
    let fallback;
    let effective_sni = if trimmed.is_empty() {
        fallback = derive_auto_sni("", None);
        fallback.as_str()
    } else {
        trimmed
    };

    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .context("failed to generate ECDSA P-256 keypair")?;
    let mut sans = vec![effective_sni.to_owned()];
    if !effective_sni.eq_ignore_ascii_case("localhost") {
        sans.push("localhost".to_owned());
    }
    let mut params =
        CertificateParams::new(sans).context("failed to construct certificate params")?;

    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, effective_sni);
    params.distinguished_name = dn;

    let mut serial = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut serial);
    serial[0] &= 0x7f;
    serial[0] |= 0x01;
    params.serial_number = Some(SerialNumber::from_slice(&serial));

    let now = Utc::now();
    let start = now - ChronoDuration::days(7);
    let end = now + ChronoDuration::days(83);
    params.not_before = date_time_ymd(start.year(), start.month() as u8, start.day() as u8);
    params.not_after = date_time_ymd(end.year(), end.month() as u8, end.day() as u8);

    let cert = params
        .self_signed(&key_pair)
        .context("failed to self-sign ECDSA P-256 certificate")?;
    let cert_der = cert.der().clone();
    let priv_der = PrivatePkcs8KeyDer::from(key_pair.serialize_der());
    Ok((vec![cert_der], priv_der.into()))
}

pub fn load_pem_cert_and_key(
    cert_path: &Path,
    key_path: &Path,
) -> anyhow::Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let cert_iter = CertificateDer::pem_file_iter(cert_path).with_context(|| {
        format!(
            "failed to open stealth cert PEM file '{}'",
            cert_path.display()
        )
    })?;
    let mut certs = Vec::new();
    for item in cert_iter {
        let cert = item.with_context(|| {
            format!(
                "failed to parse certificate in stealth cert PEM file '{}'",
                cert_path.display()
            )
        })?;
        certs.push(cert);
    }
    if certs.is_empty() {
        anyhow::bail!(
            "stealth cert PEM file '{}' contains no certificates",
            cert_path.display()
        );
    }

    let key = PrivateKeyDer::from_pem_file(key_path).with_context(|| {
        format!(
            "failed to load stealth private key PEM file '{}'",
            key_path.display()
        )
    })?;
    Ok((certs, key))
}

pub fn build_server_quic_crypto(
    stealth_sni: &str,
    cert_path: Option<&Path>,
    key_path: Option<&Path>,
) -> anyhow::Result<Arc<QuicServerConfig>> {
    let (certs, key) = match (cert_path, key_path) {
        (Some(cert), Some(key)) => load_pem_cert_and_key(cert, key)?,
        (None, None) => generate_ephemeral_p256_cert(stealth_sni)?,
        _ => {
            anyhow::bail!("stealth_cert_path and stealth_key_path must both be configured together")
        }
    };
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

async fn consume_h3_grease_frame(recv: &mut RecvStream) -> Result<(), TunnelError> {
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
    if pad_len > 0 {
        let mut discard = [0u8; MAX_AUTH_GREASE_PADDING_LEN];
        recv.read_exact(&mut discard[..pad_len])
            .await
            .map_err(|e| {
                TunnelError::ProtocolError(format!("quic-hy2 GREASE payload read failed: {e}"))
            })?;
    }
    Ok(())
}

/// Performs client-side mutual TLS 1.3 exporter authentication on Control Stream 0.
pub async fn client_authenticate_stream0(
    conn: &Connection,
    send: &mut SendStream,
    recv: &mut RecvStream,
    secret_key: &[u8; 32],
    local_rx_bps: u64,
) -> Result<(SendStream, AuthOutcome), TunnelError> {
    let ekm = export_session_ekm(conn)?;
    let ctrl_send = open_h3_control_stream(conn, CLIENT_AUTH_TIMEOUT).await?;

    let mut client_nonce = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut client_nonce);
    let client_mac = compute_client_mac(secret_key, &ekm, &client_nonce);

    let mut preface =
        Vec::with_capacity(CLIENT_PREFACE_FIXED_LEN + 3 + MAX_AUTH_GREASE_PADDING_LEN);
    preface.extend_from_slice(&CLIENT_PREFACE_HEADER);
    preface.extend_from_slice(&client_nonce);
    preface.extend_from_slice(&client_mac);
    preface.extend_from_slice(&local_rx_bps.to_be_bytes());
    append_random_h3_grease_frame(&mut preface);

    tokio::time::timeout(CLIENT_AUTH_TIMEOUT, async {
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

        consume_h3_grease_frame(recv).await?;

        let mut rx_bps_bytes = [0u8; RX_BPS_LEN];
        rx_bps_bytes.copy_from_slice(&reply_body[NONCE_LEN + HMAC_LEN..]);
        Ok((
            ctrl_send,
            AuthOutcome {
                peer_rx_bps: u64::from_be_bytes(rx_bps_bytes),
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
/// authentication within 3s, and serving an RFC 9114/9204 HTTP/3 `404` decoy to any unauthorized probe.
pub async fn server_authenticate_connection(
    conn: &Connection,
    secret_key: &[u8; 32],
    server_rx_bps: u64,
) -> Result<(SendStream, RecvStream, SendStream, AuthOutcome), TunnelError> {
    let ekm = export_session_ekm(conn)?;
    let ctrl_send = open_h3_control_stream(conn, SERVER_AUTH_TIMEOUT).await?;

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
            // Prober opened TLS/QUIC session without opening a request stream: unidirectional
            // HTTP/3 control stream SETTINGS was already sent; close cleanly with H3_NO_ERROR.
            conn.close(H3_NO_ERROR_CODE.into(), b"");
            drop(ctrl_send);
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
        emit_h3_decoy_and_close(conn, send, ctrl_send).await;
        return Err(TunnelError::InvalidPacket(
            "quic-hy2 wrong network secret served HTTP/3 404 decoy".to_owned(),
        ));
    }

    if let Err(err) = tokio::time::timeout(SERVER_AUTH_TIMEOUT, consume_h3_grease_frame(&mut recv))
        .await
        .map_err(TunnelError::Timeout)
        .and_then(|res| res)
    {
        emit_h3_decoy_and_close(conn, send, ctrl_send).await;
        return Err(err);
    }

    let mut rx_bps_bytes = [0u8; RX_BPS_LEN];
    rx_bps_bytes.copy_from_slice(&body[NONCE_LEN + HMAC_LEN..]);
    let peer_rx_bps = u64::from_be_bytes(rx_bps_bytes);

    let mut server_nonce = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut server_nonce);
    let server_mac = compute_server_mac(secret_key, &ekm, &client_nonce, &server_nonce);

    let mut reply = Vec::with_capacity(SERVER_REPLY_FIXED_LEN + 3 + MAX_AUTH_GREASE_PADDING_LEN);
    reply.extend_from_slice(&SERVER_REPLY_HEADER);
    reply.extend_from_slice(&server_nonce);
    reply.extend_from_slice(&server_mac);
    reply.extend_from_slice(&server_rx_bps.to_be_bytes());
    append_random_h3_grease_frame(&mut reply);

    tokio::time::timeout(SERVER_AUTH_TIMEOUT, send.write_all(&reply))
        .await
        .map_err(TunnelError::Timeout)?
        .map_err(|e| {
            TunnelError::ProtocolError(format!("quic-hy2 server auth write failed: {e}"))
        })?;

    Ok((send, recv, ctrl_send, AuthOutcome { peer_rx_bps }))
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use rcgen::generate_simple_self_signed;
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

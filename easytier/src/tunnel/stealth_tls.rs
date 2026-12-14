use std::{
    path::Path,
    sync::{Arc, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::Context as _;
use blake2::{Blake2b, digest::consts::U32};
use parking_lot::Mutex;
use rand::{Rng as _, RngCore as _};
use rcgen::{
    CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, KeyPair,
    PKCS_ECDSA_P256_SHA256, SerialNumber, date_time_ymd,
};
use rustls::pki_types::{
    CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime, pem::PemObject as _,
};
use sha2::Digest as _;

type Blake2b256 = Blake2b<U32>;

/// Rotate cached ephemeral self-signed P-256 certificates every 30 days (well within their 90-day
/// X.509 validity window) so long-running daemons never serve an expired leaf certificate.
pub const EPHEMERAL_CERT_ROTATION_INTERVAL: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// Minimum wall-clock interval between consecutive `stat()` polls for configured PEM cert/key
/// files so bursts of TLS handshakes do not issue `std::fs::metadata` on every connection.
pub const PEM_STAT_POLL_INTERVAL: Duration = Duration::from_secs(5);
const EPHEMERAL_NOT_BEFORE_MIN_BACKDATE_SECS: u64 = 2 * 60 * 60;
const EPHEMERAL_NOT_BEFORE_MAX_BACKDATE_SECS: u64 = 48 * 60 * 60;
const EPHEMERAL_VALIDITY_SECS: u64 = 90 * 24 * 60 * 60;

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

pub fn is_usable_sni_domain(domain: &str) -> bool {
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

pub fn is_domain_host(domain: &str) -> bool {
    is_usable_sni_domain(domain)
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

pub fn resolve_server_sni(flags_stealth_sni: &str, network_name: &str) -> String {
    let trimmed = flags_stealth_sni.trim();
    if !trimmed.is_empty() {
        trimmed.to_owned()
    } else {
        derive_auto_sni(network_name, None)
    }
}

#[derive(Debug)]
pub struct ExporterBoundCertVerifier {
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ExporterBoundCertVerifier {
    pub fn new(provider: Arc<rustls::crypto::CryptoProvider>) -> Arc<Self> {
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
        // Ephemeral or operator-supplied server X.509 cert is accepted at the TLS record layer;
        // mutual peer identity is cryptographically bound to this exact TLS 1.3 session via
        // RFC 5705/8446 Exporter Keying Material HMAC before any EasyTier frame is sent or accepted.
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
    let sans = vec![effective_sni.to_owned()];
    let mut params =
        CertificateParams::new(sans).context("failed to construct certificate params")?;

    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, effective_sni);
    params.distinguished_name = dn;

    let mut rng = rand::thread_rng();
    let mut serial = [0u8; 16];
    rng.fill_bytes(&mut serial);
    serial[0] &= 0x7f;
    serial[0] |= 0x01;
    params.serial_number = Some(SerialNumber::from_slice(&serial));
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];

    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_else(|_| Duration::from_secs(1_700_000_000))
        .as_secs();
    let backdate_secs = rng
        .gen_range(EPHEMERAL_NOT_BEFORE_MIN_BACKDATE_SECS..=EPHEMERAL_NOT_BEFORE_MAX_BACKDATE_SECS);
    let mut start_unix = now_unix.saturating_sub(backdate_secs);
    // Avoid deterministic 00:00:00Z midnight timestamps on ephemeral certificates.
    if start_unix.is_multiple_of(86_400) {
        start_unix = start_unix.saturating_sub(137);
    }
    let end_unix = start_unix + EPHEMERAL_VALIDITY_SECS;
    let unix_epoch = date_time_ymd(1970, 1, 1);
    params.not_before = unix_epoch + Duration::from_secs(start_unix);
    params.not_after = unix_epoch + Duration::from_secs(end_unix);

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

pub fn load_server_cert_and_key(
    stealth_sni: &str,
    cert_path: Option<&Path>,
    key_path: Option<&Path>,
) -> anyhow::Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    match (cert_path, key_path) {
        (Some(cert), Some(key)) => load_pem_cert_and_key(cert, key),
        (None, None) => generate_ephemeral_p256_cert(stealth_sni),
        _ => {
            anyhow::bail!("stealth_cert_path and stealth_key_path must both be configured together")
        }
    }
}

pub fn build_tls13_server_config(
    stealth_sni: &str,
    cert_path: Option<&Path>,
    key_path: Option<&Path>,
    alpn_protocols: Vec<Vec<u8>>,
) -> anyhow::Result<rustls::ServerConfig> {
    let (certs, key) = load_server_cert_and_key(stealth_sni, cert_path, key_path)?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls_config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("TLS 1.3 unavailable in ring provider")?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("failed to build rustls ServerConfig")?;
    tls_config.alpn_protocols = alpn_protocols;
    tls_config.max_early_data_size = 0;
    Ok(tls_config)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PemMtimeStamp {
    pub cert_mtime: Option<SystemTime>,
    pub cert_len: u64,
    pub key_mtime: Option<SystemTime>,
    pub key_len: u64,
}

pub fn read_pem_mtime_stamp(cert_path: &Path, key_path: &Path) -> anyhow::Result<PemMtimeStamp> {
    let cert_meta = std::fs::metadata(cert_path).with_context(|| {
        format!(
            "failed to stat stealth cert PEM file '{}'",
            cert_path.display()
        )
    })?;
    let key_meta = std::fs::metadata(key_path).with_context(|| {
        format!(
            "failed to stat stealth key PEM file '{}'",
            key_path.display()
        )
    })?;
    Ok(PemMtimeStamp {
        cert_mtime: cert_meta.modified().ok(),
        cert_len: cert_meta.len(),
        key_mtime: key_meta.modified().ok(),
        key_len: key_meta.len(),
    })
}

pub struct CachedServerTlsConfig {
    sni: String,
    cert_path: String,
    key_path: String,
    alpn_protocols: Vec<Vec<u8>>,
    loaded_at: Instant,
    last_checked: Instant,
    pem_stamp: Option<PemMtimeStamp>,
    config: Arc<rustls::ServerConfig>,
}

#[derive(Default)]
pub struct ServerTlsConfigCache {
    inner: OnceLock<Arc<Mutex<Option<CachedServerTlsConfig>>>>,
}

impl ServerTlsConfigCache {
    pub const fn new() -> Self {
        Self {
            inner: OnceLock::new(),
        }
    }

    fn state(&self) -> &Arc<Mutex<Option<CachedServerTlsConfig>>> {
        self.inner.get_or_init(|| Arc::new(Mutex::new(None)))
    }

    pub fn get_or_reload(
        &self,
        effective_sni: &str,
        cert_path: &str,
        key_path: &str,
        alpn_protocols: &[Vec<u8>],
    ) -> anyhow::Result<(Arc<rustls::ServerConfig>, bool)> {
        self.get_or_reload_at(
            effective_sni,
            cert_path,
            key_path,
            alpn_protocols,
            Instant::now(),
            EPHEMERAL_CERT_ROTATION_INTERVAL,
        )
    }

    pub fn get_or_reload_at(
        &self,
        effective_sni: &str,
        cert_path: &str,
        key_path: &str,
        alpn_protocols: &[Vec<u8>],
        now: Instant,
        rotation_interval: Duration,
    ) -> anyhow::Result<(Arc<rustls::ServerConfig>, bool)> {
        Self::get_or_reload_in_state(
            self.state(),
            effective_sni,
            cert_path,
            key_path,
            alpn_protocols,
            now,
            rotation_interval,
        )
    }

    pub(crate) async fn get_or_reload_async(
        &self,
        effective_sni: &str,
        cert_path: &str,
        key_path: &str,
        alpn_protocols: &[Vec<u8>],
    ) -> anyhow::Result<(Arc<rustls::ServerConfig>, bool)> {
        let trimmed_cert = cert_path.trim();
        let trimmed_key = key_path.trim();
        let now = Instant::now();

        // Fast-path in-memory hit for both ephemeral certificates (30d rotation) and configured
        // PEM files within the 5s stat TTL (zero blocking I/O, zero spawn_blocking overhead).
        if (trimmed_cert.is_empty() && trimmed_key.is_empty())
            || (!trimmed_cert.is_empty() && !trimmed_key.is_empty())
        {
            let guard = self.state().lock();
            if let Some(cached) = guard.as_ref()
                && cached.sni == effective_sni
                && cached.cert_path == trimmed_cert
                && cached.key_path == trimmed_key
                && cached.alpn_protocols == alpn_protocols
            {
                let fresh = if trimmed_cert.is_empty() {
                    cached.pem_stamp.is_none()
                        && now
                            .checked_duration_since(cached.loaded_at)
                            .unwrap_or_default()
                            < EPHEMERAL_CERT_ROTATION_INTERVAL
                } else {
                    cached.pem_stamp.is_some()
                        && now
                            .checked_duration_since(cached.last_checked)
                            .unwrap_or_default()
                            < PEM_STAT_POLL_INTERVAL
                };
                if fresh {
                    return Ok((cached.config.clone(), false));
                }
            }
        }

        let state = self.state().clone();
        let sni = effective_sni.to_owned();
        let cert = cert_path.to_owned();
        let key = key_path.to_owned();
        let alpn = alpn_protocols.to_vec();
        tokio::task::spawn_blocking(move || {
            Self::get_or_reload_in_state(
                &state,
                &sni,
                &cert,
                &key,
                &alpn,
                Instant::now(),
                EPHEMERAL_CERT_ROTATION_INTERVAL,
            )
        })
        .await
        .context("stealth TLS config reload task panicked")?
    }

    fn get_or_reload_in_state(
        state: &Mutex<Option<CachedServerTlsConfig>>,
        effective_sni: &str,
        cert_path: &str,
        key_path: &str,
        alpn_protocols: &[Vec<u8>],
        now: Instant,
        rotation_interval: Duration,
    ) -> anyhow::Result<(Arc<rustls::ServerConfig>, bool)> {
        let trimmed_cert = cert_path.trim();
        let trimmed_key = key_path.trim();
        let (cert_opt, key_opt) = match (trimmed_cert.is_empty(), trimmed_key.is_empty()) {
            (true, true) => (None, None),
            (false, false) => (Some(Path::new(trimmed_cert)), Some(Path::new(trimmed_key))),
            _ => {
                anyhow::bail!(
                    "stealth_cert_path and stealth_key_path must both be configured together"
                )
            }
        };

        // Fast-path cache check before touching the filesystem (`std::fs::metadata`):
        // - Ephemeral certs stay valid until `rotation_interval` (30d).
        // - Configured PEM certs throttle `stat()` checks to `PEM_STAT_POLL_INTERVAL` (>= 5s).
        {
            let guard = state.lock();
            if let Some(cached) = guard.as_ref()
                && cached.sni == effective_sni
                && cached.cert_path == trimmed_cert
                && cached.key_path == trimmed_key
                && cached.alpn_protocols == alpn_protocols
            {
                let fresh = match (cert_opt, key_opt, cached.pem_stamp) {
                    (None, None, None) => {
                        now.checked_duration_since(cached.loaded_at)
                            .unwrap_or_default()
                            < rotation_interval
                    }
                    (Some(_), Some(_), Some(_)) => {
                        now.checked_duration_since(cached.last_checked)
                            .unwrap_or_default()
                            < PEM_STAT_POLL_INTERVAL
                    }
                    _ => false,
                };
                if fresh {
                    return Ok((cached.config.clone(), false));
                }
            }
        }

        let current_pem_stamp = match (cert_opt, key_opt) {
            (Some(c), Some(k)) => Some(read_pem_mtime_stamp(c, k)?),
            _ => None,
        };

        let mut guard = state.lock();
        if let Some(cached) = guard.as_mut()
            && cached.sni == effective_sni
            && cached.cert_path == trimmed_cert
            && cached.key_path == trimmed_key
            && cached.alpn_protocols == alpn_protocols
        {
            let fresh = match (cached.pem_stamp, current_pem_stamp) {
                (None, None) => {
                    now.checked_duration_since(cached.loaded_at)
                        .unwrap_or_default()
                        < rotation_interval
                }
                (Some(prev), Some(curr)) if prev == curr => {
                    cached.last_checked = now;
                    true
                }
                _ => false,
            };
            if fresh {
                return Ok((cached.config.clone(), false));
            }
        }

        let built = match build_tls13_server_config(
            effective_sni,
            cert_opt,
            key_opt,
            alpn_protocols.to_vec(),
        ) {
            Ok(cfg) => Arc::new(cfg),
            Err(err) => {
                // If an external ACME renewer updated cert.pem milliseconds before key.pem,
                // retain the previous working TLS config without updating pem_stamp so the
                // next handshake retries cleanly once both files settle.
                if let Some(cached) = guard.as_ref()
                    && current_pem_stamp.is_some()
                    && cached.cert_path == trimmed_cert
                    && cached.key_path == trimmed_key
                    && cached.alpn_protocols == alpn_protocols
                {
                    tracing::warn!(
                        ?err,
                        cert_path = trimmed_cert,
                        key_path = trimmed_key,
                        "transient failure hot-reloading renewed stealth PEM files; keeping previous active certificate"
                    );
                    return Ok((cached.config.clone(), false));
                }
                return Err(err);
            }
        };

        *guard = Some(CachedServerTlsConfig {
            sni: effective_sni.to_owned(),
            cert_path: trimmed_cert.to_owned(),
            key_path: trimmed_key.to_owned(),
            alpn_protocols: alpn_protocols.to_vec(),
            loaded_at: now,
            last_checked: now,
            pem_stamp: current_pem_stamp,
            config: built.clone(),
        });
        Ok((built, true))
    }
}

pub fn build_tls13_client_config(
    alpn_protocols: Vec<Vec<u8>>,
) -> anyhow::Result<rustls::ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls_config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("TLS 1.3 unavailable in ring provider")?
        .dangerous()
        .with_custom_certificate_verifier(ExporterBoundCertVerifier::new(provider))
        .with_no_client_auth();
    tls_config.alpn_protocols = alpn_protocols;
    tls_config.enable_sni = true;
    tls_config.enable_early_data = false;
    Ok(tls_config)
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use rcgen::generate_simple_self_signed;
    use tempfile::NamedTempFile;

    use super::*;

    /// DER-encoded `id-kp-serverAuth` OID (`1.3.6.1.5.5.7.3.1`).
    const OID_SERVER_AUTH_DER: [u8; 10] =
        [0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01];

    fn extract_utctime_fields(der: &[u8]) -> Vec<String> {
        let mut out = Vec::new();
        let mut i = 0usize;
        while i + 2 < der.len() {
            if der[i] == 0x17
                && der[i + 1] == 13
                && i + 15 <= der.len()
                && let Ok(s) = std::str::from_utf8(&der[i + 2..i + 15])
                && s.ends_with('Z')
                && s[..12].bytes().all(|b| b.is_ascii_digit())
            {
                out.push(s.to_owned());
                i += 15;
                continue;
            }
            i += 1;
        }
        out
    }

    #[test]
    fn ephemeral_p256_cert_has_server_auth_eku_and_jittered_non_midnight_90d_validity() {
        crate::utils::init_crypto_provider();
        for _ in 0..8 {
            let (certs, _key) = generate_ephemeral_p256_cert("edge.example.com").unwrap();
            assert_eq!(certs.len(), 1);
            let der = certs[0].as_ref();
            assert!(
                der.windows(OID_SERVER_AUTH_DER.len())
                    .any(|w| w == OID_SERVER_AUTH_DER),
                "ephemeral cert must contain ExtendedKeyUsage::ServerAuth OID"
            );

            let times = extract_utctime_fields(der);
            assert_eq!(
                times.len(),
                2,
                "expected [not_before, not_after] UTCTime in DER, got {times:?}"
            );
            let not_before_str = &times[0];
            let not_after_str = &times[1];
            // UTCTime format is YYMMDDHHMMSSZ -> HHMMSS is slice [6..12].
            assert_ne!(
                &not_before_str[6..12],
                "000000",
                "not_before must not sit at deterministic 00:00:00Z midnight: {not_before_str}"
            );
            assert_eq!(
                &not_before_str[6..12],
                &not_after_str[6..12],
                "+90d validity should preserve exact non-midnight time-of-day"
            );

            let parse_utctime = |raw: &str| -> chrono::NaiveDateTime {
                chrono::NaiveDateTime::parse_from_str(raw, "%y%m%d%H%M%SZ").unwrap()
            };
            let nb = parse_utctime(not_before_str);
            let na = parse_utctime(not_after_str);
            assert_eq!((na - nb).num_seconds(), EPHEMERAL_VALIDITY_SECS as i64);

            let now = chrono::Utc::now().naive_utc();
            let backdated_secs = (now - nb).num_seconds();
            assert!(
                (7_000..=175_000).contains(&backdated_secs),
                "not_before backdate {backdated_secs}s outside expected 2..48h window"
            );
        }
    }

    #[test]
    fn server_tls_config_cache_rotates_ephemeral_after_30_days_and_hot_reloads_pem_mtime() {
        crate::utils::init_crypto_provider();
        let cache = ServerTlsConfigCache::new();
        let alpn = vec![b"h2".to_vec()];
        let t0 = Instant::now();

        // 1. Ephemeral certificate cache hit within 30 days, auto-rotation at >= 30 days.
        let (ephem_1, rebuilt_1) = cache
            .get_or_reload_at(
                "ephem.example.net",
                "",
                "",
                &alpn,
                t0,
                EPHEMERAL_CERT_ROTATION_INTERVAL,
            )
            .unwrap();
        assert!(rebuilt_1);

        let (ephem_2, rebuilt_2) = cache
            .get_or_reload_at(
                "ephem.example.net",
                "",
                "",
                &alpn,
                t0 + Duration::from_secs(29 * 24 * 3600),
                EPHEMERAL_CERT_ROTATION_INTERVAL,
            )
            .unwrap();
        assert!(!rebuilt_2);
        assert!(Arc::ptr_eq(&ephem_1, &ephem_2));

        let (ephem_3, rebuilt_3) = cache
            .get_or_reload_at(
                "ephem.example.net",
                "",
                "",
                &alpn,
                t0 + EPHEMERAL_CERT_ROTATION_INTERVAL + Duration::from_secs(1),
                EPHEMERAL_CERT_ROTATION_INTERVAL,
            )
            .unwrap();
        assert!(rebuilt_3, "ephemeral cert must rotate after 30 days");
        assert!(!Arc::ptr_eq(&ephem_1, &ephem_3));

        // 2. PEM file mtime hot-reload on renewal.
        let cert_v1 = generate_simple_self_signed(vec!["acme.example.net".to_owned()]).unwrap();
        let cert_v2 = generate_simple_self_signed(vec![
            "acme.example.net".to_owned(),
            "www.acme.example.net".to_owned(),
        ])
        .unwrap();

        let mut cert_file = NamedTempFile::new().unwrap();
        cert_file.write_all(cert_v1.cert.pem().as_bytes()).unwrap();
        cert_file.flush().unwrap();
        let mut key_file = NamedTempFile::new().unwrap();
        key_file
            .write_all(cert_v1.signing_key.serialize_pem().as_bytes())
            .unwrap();
        key_file.flush().unwrap();

        let cert_path_str = cert_file.path().display().to_string();
        let key_path_str = key_file.path().display().to_string();

        let t_pem = Instant::now();
        let (pem_cfg_1, pem_rebuilt_1) = cache
            .get_or_reload_at(
                "acme.example.net",
                &cert_path_str,
                &key_path_str,
                &alpn,
                t_pem,
                EPHEMERAL_CERT_ROTATION_INTERVAL,
            )
            .unwrap();
        assert!(pem_rebuilt_1);

        let (pem_cfg_same, pem_rebuilt_same) = cache
            .get_or_reload_at(
                "acme.example.net",
                &cert_path_str,
                &key_path_str,
                &alpn,
                t_pem + Duration::from_secs(1),
                EPHEMERAL_CERT_ROTATION_INTERVAL,
            )
            .unwrap();
        assert!(!pem_rebuilt_same);
        assert!(Arc::ptr_eq(&pem_cfg_1, &pem_cfg_same));

        // Simulate ACME renewal writing updated cert + key onto the exact same paths.
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(cert_file.path(), cert_v2.cert.pem().as_bytes()).unwrap();
        std::fs::write(
            key_file.path(),
            cert_v2.signing_key.serialize_pem().as_bytes(),
        )
        .unwrap();
        // Explicitly bump mtime as well for coarse-granularity filesystems.
        let bumped = SystemTime::now() + Duration::from_secs(10);
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .open(cert_file.path())
            .and_then(|f| f.set_modified(bumped));
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .open(key_file.path())
            .and_then(|f| f.set_modified(bumped));

        // Within the 5s stat TTL, disk is NOT polled yet (avoids per-connection fs::metadata).
        let (pem_cfg_throttled, pem_rebuilt_throttled) = cache
            .get_or_reload_at(
                "acme.example.net",
                &cert_path_str,
                &key_path_str,
                &alpn,
                t_pem + Duration::from_secs(2),
                EPHEMERAL_CERT_ROTATION_INTERVAL,
            )
            .unwrap();
        assert!(!pem_rebuilt_throttled);
        assert!(Arc::ptr_eq(&pem_cfg_1, &pem_cfg_throttled));

        // Once the >= 5s stat TTL expires, PEM cert renewal on disk triggers hot-reload.
        let (pem_cfg_2, pem_rebuilt_2) = cache
            .get_or_reload_at(
                "acme.example.net",
                &cert_path_str,
                &key_path_str,
                &alpn,
                t_pem + PEM_STAT_POLL_INTERVAL + Duration::from_millis(1),
                EPHEMERAL_CERT_ROTATION_INTERVAL,
            )
            .unwrap();
        assert!(
            pem_rebuilt_2,
            "PEM cert renewal on disk must trigger hot-reload once stat TTL expires"
        );
        assert!(!Arc::ptr_eq(&pem_cfg_1, &pem_cfg_2));
    }
}
